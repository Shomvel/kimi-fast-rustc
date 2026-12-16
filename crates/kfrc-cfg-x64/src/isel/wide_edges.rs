//! A wide register return is sometimes tested by one word, with a full
//! copy on just one edge. Bind the load to that return register and emit
//! stores at the copy. No address is passed for this ABI's return place.

use super::*;
use kfrc_cfg_ir::ir::BlockData;
use kfrc_cfg_ir::pointer::scalar_const_u64;

#[cfg(test)]
#[path = "wide_edges_tests.rs"]
mod tests;

#[derive(Clone, Copy)]
pub(super) struct WideCopy {
    pub(super) call: ValueId,
    pub(super) start_word: usize,
    pub(super) num_words: usize,
}

#[derive(Clone, Copy)]
pub(super) struct WideSubLoad {
    pub(super) src_reg: VReg,
    pub(super) shift_bits: u8,
    pub(super) bytes: u8,
    pub(super) signed: bool,
}

#[derive(Clone, Copy)]
pub(super) enum WideCalleeWord {
    Uninit,
    Mem,
    Val { val: ValueId, high: bool, shift: u8 },
    CopyWord { copy_inst: ValueId, src_ptr: ValueId, src_off: i32 },
}

#[derive(Default)]
pub(super) struct WideEdges {
    pub(super) calls: HashMap<ValueId, Vec<VReg>>,
    pub(super) copies: HashMap<ValueId, WideCopy>,
    pub(super) loads: HashSet<ValueId>,
    pub(super) sub_loads: HashMap<ValueId, WideSubLoad>,
    pub(super) dead_addrs: HashSet<ValueId>,
    /// Callee-side `WideMultiRegReturn`: per-return-block direct word sources.
    pub(super) callee_rets: HashMap<BlockId, Vec<WideCalleeWord>>,
    /// Callee-side `Store`/`CopyBytes` instructions forwarded directly into `WIDE_RET_REGS`.
    pub(super) callee_skipped_writes: HashSet<ValueId>,
    /// No surviving address use or return word needs the private sret buffer.
    pub(super) direct_sret: bool,
}

struct Projection {
    call: ValueId,
    load: ValueId,
    copy: ValueId,
    lane: usize,
    words: usize,
}

fn projection(
    f: &Function,
    block: &BlockData,
    preds: &[Vec<BlockId>],
    addresses: &[u8],
) -> Option<Projection> {
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = block.term
    else {
        return None;
    };
    let mut it = block
        .insts
        .iter()
        .rev()
        .copied()
        .filter(|&v| !f.inst(v).is_dead() && f.inst(v).op != Opcode::Const);
    let cmp = f.inst(cond);
    if it.next()? != cond
        || cmp.op != Opcode::BinOp
        || !matches!(decode_binop(cmp.aux), BinaryOp::Eq | BinaryOp::Ne)
        || cmp.uses != 1
        || f.inst(ValueId(cmp.b)).op != Opcode::Const
    {
        return None;
    }
    let load = it.next()?;
    let lr = f.inst(load);
    if cmp.a != load.0
        || lr.op != Opcode::Load
        || lr.is_pinned()
        || lr.uses != 1
        || lr.aux % 8 != 0
        || !matches!(f.types.shape(f.ty(load)), TypeShape::Int { width, .. } if width.bits(64)==64)
    {
        return None;
    }
    let call = it.next()?;
    let cr = f.inst(call);
    if cr.op != Opcode::Call || cr.uses != 0 || f.extra_slice(cr.a, cr.b).first() != Some(&lr.a) {
        return None;
    }
    let callee = &f.callees[cr.aux as usize];
    let CallingConv::WideMultiRegReturn {
        gprs: words @ 3..=6,
        xmms: 0,
    } = callee.calling_conv
    else {
        return None;
    };
    let bytes = u32::from(words) * 8;
    if callee.atomic_kind.is_some()
        || callee.symbol.starts_with(crate::asm::X86_ASM_PREFIX)
        || !matches!(callee.abi.ret, PassMode::Indirect | PassMode::Direct)
        || lr.aux >= bytes
    {
        return None;
    }
    let addr = f.inst(ValueId(lr.a));
    if addr.op != Opcode::SlotAddr || addr.uses != 3 || addresses[addr.aux as usize] != 1 {
        return None;
    }
    let slot = &f.slots[addr.aux as usize];
    if slot.is_indirect_ret || slot.size != bytes {
        return None;
    }
    for target in [then_target, else_target] {
        if target.block == BlockId(0) || preds[target.block.index()].len() != 1 {
            continue;
        }
        let Some(copy) = f.blocks[target.block.index()]
            .insts
            .iter()
            .copied()
            .find(|&v| {
                !f.inst(v).is_dead() && !matches!(f.inst(v).op, Opcode::Const | Opcode::SlotAddr)
            })
        else {
            continue;
        };
        let r = f.inst(copy);
        if r.op != Opcode::CopyBytes || r.aux != 1 || r.uses != 0 {
            continue;
        }
        let &[dst, src, n] = f.extra_slice(r.a, r.b) else {
            continue;
        };
        // Return-place forwarding may already have replaced the final
        // local by the caller's output parameter. It cannot alias the
        // callee-private slot whose only uses we counted above.
        let out = ValueId(dst);
        let dest = f.inst(out);
        let local = dest.op == Opcode::SlotAddr
            && dest.aux != addr.aux
            && f.slots[dest.aux as usize].size >= bytes;
        let indirect = f.param_values.first() == Some(&out)
            && f.ty(out) == f.return_ty
            && matches!(f.types.shape(f.ty(out)), TypeShape::PlaceAddress { pointee }
                if f.types.size_align(*pointee).is_some_and(|l| l.size == u64::from(bytes)));
        if src == lr.a
            && scalar_const_u64(f, ValueId(n)) == Some(u64::from(bytes))
            && (local || indirect)
        {
            return Some(Projection {
                call,
                load,
                copy,
                lane: lr.aux as usize / 8,
                words: usize::from(words),
            });
        }
    }
    None
}

fn for_each_term_val(f: &Function, term: &Terminator, mut cb: impl FnMut(ValueId)) {
    match term {
        Terminator::Goto(t) => {
            for &a in f.edge_arg_slice(t.args) {
                cb(a);
            }
        }
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            cb(*cond);
            for &a in f.edge_arg_slice(then_target.args) {
                cb(a);
            }
            for &a in f.edge_arg_slice(else_target.args) {
                cb(a);
            }
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            cb(*discriminant);
            for &(_, t) in cases {
                for &a in f.edge_arg_slice(t.args) {
                    cb(a);
                }
            }
            for &a in f.edge_arg_slice(otherwise.args) {
                cb(a);
            }
        }
        Terminator::Return(Some(v)) => cb(*v),
        Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
}

fn for_each_term_succ(term: &Terminator, mut cb: impl FnMut(BlockId)) {
    match term {
        Terminator::Goto(t) => cb(t.block),
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            cb(then_target.block);
            cb(else_target.block);
        }
        Terminator::Switch {
            cases, otherwise, ..
        } => {
            for &(_, t) in cases {
                cb(t.block);
            }
            cb(otherwise.block);
        }
        Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
}

impl IselCtx<'_> {
    pub(super) fn prepare_wide_edges(&mut self, rpo: &[BlockId]) {
        let env = kfrc_cfg_ir::PassEnv::get();
        if !env.is_disabled("wide_edges_general") {
            self.prepare_wide_callee_ret(rpo);
        }
        let f = self.func;
        if f.slots.is_empty()
            || !f
                .callees
                .iter()
                .any(|c| matches!(c.calling_conv, CallingConv::WideMultiRegReturn { .. }))
            || env.is_disabled("wide_return_edge")
        {
            return;
        }
        if !env.is_disabled("wide_edges_general") {
            self.prepare_wide_edges_general(rpo);
            return;
        }
        if f.has_loops {
            return;
        }
        let preds = f.predecessors();
        let mut addresses = vec![0u8; f.slots.len()];
        for r in f.insts() {
            if !r.is_dead() && r.op == Opcode::SlotAddr {
                let n = &mut addresses[r.aux as usize];
                *n = n.saturating_add(1);
            }
        }
        // Allocate before block selection: cold ordering can visit a use first.
        for &bb in rpo {
            if let Some(p) = projection(f, &f.blocks[bb.index()], &preds, &addresses) {
                let regs: Vec<_> = (0..p.words).map(|_| self.alloc_vreg()).collect();
                self.val_to_vreg[p.load.index()] = Some(regs[p.lane]);
                self.wide_edges.calls.insert(p.call, regs);
                self.wide_edges.loads.insert(p.load);
                self.wide_edges.copies.insert(
                    p.copy,
                    WideCopy {
                        call: p.call,
                        start_word: 0,
                        num_words: p.words,
                    },
                );
            }
        }
    }

    /// Generalized caller-side `WideMultiRegReturn` register forwarding (`wide_edges_general`):
    /// binds any unescaped local `SlotAddr` passed as `sret` to a `WideMultiRegReturn` call
    /// directly to `ret_vregs[0..words]` when every dominated use is an 8B/16B/sub-word GPR
    /// `Load` or an 8B-aligned `CopyBytes`, eliminating all caller stack spill/reload traffic.
    fn prepare_wide_edges_general(&mut self, rpo: &[BlockId]) {
        let f = self.func;
        let mut addresses = vec![0u8; f.slots.len()];
        for &bb in rpo {
            for &v in &f.blocks[bb.index()].insts {
                let r = f.inst(v);
                if !r.is_dead() && r.op == Opcode::SlotAddr {
                    let n = &mut addresses[r.aux as usize];
                    *n = n.saturating_add(1);
                }
            }
        }

        // Collect candidate `WideMultiRegReturn` calls writing into a single-address private slot.
        struct Cand {
            call: ValueId,
            bb: BlockId,
            pos: usize,
            dst_arg: ValueId,
            words: usize,
        }
        let mut cands: Vec<Cand> = Vec::new();
        for &bb in rpo {
            for (pos, &v) in f.blocks[bb.index()].insts.iter().enumerate() {
                let cr = f.inst(v);
                if cr.is_dead() || cr.op != Opcode::Call || cr.uses != 0 {
                    continue;
                }
                let callee = &f.callees[cr.aux as usize];
                let CallingConv::WideMultiRegReturn {
                    gprs: words @ 3..=6,
                    xmms: 0,
                } = callee.calling_conv
                else {
                    continue;
                };
                if callee.atomic_kind.is_some()
                    || callee.symbol.starts_with(crate::asm::X86_ASM_PREFIX)
                    || !matches!(callee.abi.ret, PassMode::Indirect | PassMode::Direct)
                {
                    continue;
                }
                let raw_args = f.extra_slice(cr.a, cr.b);
                let Some(&dst_raw) = raw_args.first() else {
                    continue;
                };
                let dst_arg = ValueId(dst_raw);
                let addr = f.inst(dst_arg);
                if addr.is_dead()
                    || addr.op != Opcode::SlotAddr
                    || addresses[addr.aux as usize] != 1
                {
                    continue;
                }
                let slot = &f.slots[addr.aux as usize];
                let bytes = u32::from(words) * 8;
                if slot.is_indirect_ret || slot.size < bytes {
                    continue;
                }
                cands.push(Cand {
                    call: v,
                    bb,
                    pos,
                    dst_arg,
                    words: usize::from(words),
                });
            }
        }
        if cands.is_empty() {
            return;
        }

        let dom = kfrc_cfg_ir::ir::DomTree::build(f);
        let n_insts = f.num_insts();
        let mut val_loc: Vec<(BlockId, usize)> = vec![(BlockId::NONE, 0); n_insts];
        let mut inst_users: Vec<Vec<ValueId>> = vec![Vec::new(); n_insts];
        let mut term_used: HashSet<ValueId> = HashSet::default();
        for &bb in rpo {
            let block = &f.blocks[bb.index()];
            for (pos, &v) in block.insts.iter().enumerate() {
                if f.inst(v).is_dead() {
                    continue;
                }
                val_loc[v.index()] = (bb, pos);
                f.for_each_operand(v, |op| {
                    if op.is_valid() && op.index() < n_insts {
                        let list = &mut inst_users[op.index()];
                        if list.last() != Some(&v) {
                            list.push(v);
                        }
                    }
                });
            }
            for_each_term_val(f, &block.term, |op| {
                if op.is_valid() {
                    term_used.insert(op);
                }
            });
        }

        for cand in cands {
            let bytes = (cand.words as u32) * 8;
            // Transitive closure of pure address projections from `cand.dst_arg`.
            let mut addr_offs: HashMap<ValueId, u32> = HashMap::default();
            let mut work: Vec<(ValueId, u32)> = vec![(cand.dst_arg, 0)];
            addr_offs.insert(cand.dst_arg, 0);
            let mut valid = true;
            while let Some((p, off)) = work.pop() {
                if f.inst(p).is_pinned() || term_used.contains(&p) {
                    valid = false;
                    break;
                }
                for &u in &inst_users[p.index()] {
                    let ur = f.inst(u);
                    if ur.is_dead() {
                        continue;
                    }
                    let proj_off = match ur.op {
                        Opcode::Copy if ValueId(ur.a) == p => Some(off),
                        Opcode::Cast
                            if ValueId(ur.a) == p
                                && matches!(
                                    decode_cast(ur.aux),
                                    CastKind::PtrToPtr | CastKind::Transmute
                                )
                                && f.types.size_align(f.ty(u)).map(|s| s.size) == Some(8)
                                && f.types.size_align(f.ty(p)).map(|s| s.size) == Some(8) =>
                        {
                            Some(off)
                        }
                        Opcode::FieldAddr if ValueId(ur.a) == p => off.checked_add(ur.aux),
                        _ => None,
                    };
                    if let Some(new_off) = proj_off {
                        if let Some(&prev) = addr_offs.get(&u) {
                            if prev != new_off {
                                valid = false;
                                break;
                            }
                        } else {
                            addr_offs.insert(u, new_off);
                            work.push((u, new_off));
                        }
                    }
                }
                if !valid {
                    break;
                }
            }
            if !valid {
                continue;
            }

            enum Action {
                Load8 { inst: ValueId, lane: usize },
                Load16 { inst: ValueId, lane: usize },
                SubLoad { inst: ValueId, lane: usize, shift_bits: u8, bytes: u8, signed: bool },
                Copy { inst: ValueId, start_word: usize, num_words: usize },
            }
            let mut actions: Vec<Action> = Vec::new();
            let mut seen_users: HashSet<ValueId> = HashSet::default();
            for (&p, &base_off) in &addr_offs {
                for &u in &inst_users[p.index()] {
                    if addr_offs.contains_key(&u) || !seen_users.insert(u) {
                        continue;
                    }
                    let ur = f.inst(u);
                    if ur.is_dead()
                        || matches!(ur.op, Opcode::StorageLive | Opcode::StorageDead)
                    {
                        continue;
                    }
                    if u == cand.call {
                        let raw_args = f.extra_slice(ur.a, ur.b);
                        if p != cand.dst_arg
                            || raw_args.first() != Some(&cand.dst_arg.0)
                            || raw_args[1..]
                                .iter()
                                .any(|&a| addr_offs.contains_key(&ValueId(a)))
                        {
                            valid = false;
                            break;
                        }
                        continue;
                    }
                    let (u_bb, u_pos) = val_loc[u.index()];
                    let strictly_dom = if u_bb == cand.bb {
                        u_pos > cand.pos
                    } else {
                        u_bb.is_valid() && dom.dominates(cand.bb, u_bb)
                    };
                    if !strictly_dom {
                        valid = false;
                        break;
                    }
                    match ur.op {
                        Opcode::Load if !ur.is_pinned() && ValueId(ur.a) == p => {
                            let Some(total_off) = base_off.checked_add(ur.aux) else {
                                valid = false;
                                break;
                            };
                            let ty = f.ty(u);
                            if self.float_bits_of_ty(ty).is_some()
                                || self.vec_class_of_ty(ty).is_some()
                            {
                                valid = false;
                                break;
                            }
                            let sa_size = f.types.size_align(ty).map_or(0, |sa| sa.size);
                            if sa_size == 8 && total_off % 8 == 0 && total_off < bytes {
                                actions.push(Action::Load8 {
                                    inst: u,
                                    lane: (total_off / 8) as usize,
                                });
                            } else if sa_size == 16
                                && total_off % 8 == 0
                                && total_off <= bytes - 16
                            {
                                actions.push(Action::Load16 {
                                    inst: u,
                                    lane: (total_off / 8) as usize,
                                });
                            } else if matches!(sa_size, 1 | 2 | 4)
                                && let Some((bits, signed)) = f.scalar_int_info(ty)
                                && total_off < bytes
                                && (total_off / 8) == ((total_off + sa_size as u32 - 1) / 8)
                            {
                                actions.push(Action::SubLoad {
                                    inst: u,
                                    lane: (total_off / 8) as usize,
                                    shift_bits: ((total_off % 8) * 8) as u8,
                                    bytes: sa_size as u8,
                                    signed: signed && bits == (sa_size as u8) * 8,
                                });
                            } else {
                                valid = false;
                                break;
                            }
                        }
                        Opcode::CopyBytes if ur.aux == 1 && ur.uses == 0 => {
                            let &[dst, src, n] = f.extra_slice(ur.a, ur.b) else {
                                valid = false;
                                break;
                            };
                            if src != p.0
                                || addr_offs.contains_key(&ValueId(dst))
                                || base_off % 8 != 0
                            {
                                valid = false;
                                break;
                            }
                            let Some(n_bytes) = scalar_const_u64(f, ValueId(n)) else {
                                valid = false;
                                break;
                            };
                            if n_bytes == 0
                                || n_bytes % 8 != 0
                                || n_bytes > u64::from(bytes.saturating_sub(base_off))
                            {
                                valid = false;
                                break;
                            }
                            actions.push(Action::Copy {
                                inst: u,
                                start_word: (base_off / 8) as usize,
                                num_words: (n_bytes / 8) as usize,
                            });
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                if !valid {
                    break;
                }
            }
            if !valid {
                continue;
            }

            let regs: Vec<VReg> = (0..cand.words).map(|_| self.alloc_vreg()).collect();
            for act in actions {
                match act {
                    Action::Load8 { inst, lane } => {
                        self.val_to_vreg[inst.index()] = Some(regs[lane]);
                        self.wide_edges.loads.insert(inst);
                    }
                    Action::Load16 { inst, lane } => {
                        self.val_to_vreg[inst.index()] = Some(regs[lane]);
                        self.val_to_vreg_hi[inst.index()] = Some(regs[lane + 1]);
                        self.wide_edges.loads.insert(inst);
                    }
                    Action::SubLoad {
                        inst,
                        lane,
                        shift_bits,
                        bytes,
                        signed,
                    } => {
                        self.wide_edges.sub_loads.insert(
                            inst,
                            WideSubLoad {
                                src_reg: regs[lane],
                                shift_bits,
                                bytes,
                                signed,
                            },
                        );
                    }
                    Action::Copy {
                        inst,
                        start_word,
                        num_words,
                    } => {
                        self.wide_edges.copies.insert(
                            inst,
                            WideCopy {
                                call: cand.call,
                                start_word,
                                num_words,
                            },
                        );
                    }
                }
            }
            self.wide_edges.calls.insert(cand.call, regs);
            for &p in addr_offs.keys() {
                self.wide_edges.dead_addrs.insert(p);
            }
        }
    }

    /// Callee-side `WideMultiRegReturn` direct register forwarding (`wide_edges_general`):
    /// when `sret` does not escape, forward direct block-local 8/16B (and single
    /// subword on uninitialized words) `Store`s and `CopyBytes` directly into `WIDE_RET_REGS`,
    /// and skip loading provably uninitialized upper words on tag-only return paths.
    fn prepare_wide_callee_ret(&mut self, rpo: &[BlockId]) {
        let Some((_, gprs)) = self.wide_sret_slot else {
            return;
        };
        let f = self.func;
        let Some(&sret_param) = f.param_values.first() else {
            return;
        };
        let words_n = usize::from(gprs);
        let bytes = u32::from(gprs) * 8;

        let n_insts = f.num_insts();
        let mut inst_users: Vec<Vec<ValueId>> = vec![Vec::new(); n_insts];
        let mut term_non_ret_used: HashSet<ValueId> = HashSet::default();
        for &bb in rpo {
            let block = &f.blocks[bb.index()];
            for &v in &block.insts {
                if f.inst(v).is_dead() {
                    continue;
                }
                f.for_each_operand(v, |op| {
                    if op.is_valid() && op.index() < n_insts {
                        let list = &mut inst_users[op.index()];
                        if list.last() != Some(&v) {
                            list.push(v);
                        }
                    }
                });
            }
            if !matches!(block.term, Terminator::Return(_)) {
                for_each_term_val(f, &block.term, |op| {
                    if op.is_valid() {
                        term_non_ret_used.insert(op);
                    }
                });
            }
        }

        // Collect all pure address projections derived from `sret_param` and verify non-escape.
        let mut sret_addrs: HashMap<ValueId, u32> = HashMap::default();
        let mut work: Vec<(ValueId, u32)> = vec![(sret_param, 0)];
        sret_addrs.insert(sret_param, 0);
        while let Some((p, off)) = work.pop() {
            if term_non_ret_used.contains(&p) {
                return;
            }
            for &u in &inst_users[p.index()] {
                let ur = f.inst(u);
                if ur.is_dead() {
                    continue;
                }
                let proj_off = match ur.op {
                    Opcode::Copy if ValueId(ur.a) == p => Some(off),
                    Opcode::Cast
                        if ValueId(ur.a) == p
                            && matches!(
                                decode_cast(ur.aux),
                                CastKind::PtrToPtr | CastKind::Transmute
                            )
                            && f.types.size_align(f.ty(u)).map(|s| s.size) == Some(8)
                            && f.types.size_align(f.ty(p)).map(|s| s.size) == Some(8) =>
                    {
                        Some(off)
                    }
                    Opcode::FieldAddr if ValueId(ur.a) == p => off.checked_add(ur.aux),
                    _ => None,
                };
                if let Some(new_off) = proj_off {
                    if let Some(&prev) = sret_addrs.get(&u) {
                        if prev != new_off {
                            return;
                        }
                    } else {
                        sret_addrs.insert(u, new_off);
                        work.push((u, new_off));
                    }
                }
            }
        }

        // Verify no user escapes `sret_addrs` (only Store dst, CopyBytes dst, Load src, Storage*).
        for &p in sret_addrs.keys() {
            for &u in &inst_users[p.index()] {
                if sret_addrs.contains_key(&u) {
                    continue;
                }
                let ur = f.inst(u);
                if ur.is_dead() || matches!(ur.op, Opcode::StorageLive | Opcode::StorageDead) {
                    continue;
                }
                let ok = match ur.op {
                    Opcode::Store => ValueId(ur.a) == p && !sret_addrs.contains_key(&ValueId(ur.b)),
                    Opcode::Load => ValueId(ur.a) == p,
                    Opcode::CopyBytes => {
                        let sl = f.extra_slice(ur.a, ur.b);
                        sl.len() >= 3
                            && sl[0] == p.0
                            && !sret_addrs.contains_key(&ValueId(sl[1]))
                            && !sret_addrs.contains_key(&ValueId(sl[2]))
                    }
                    _ => false,
                };
                if !ok {
                    return;
                }
            }
        }

        // Compute which blocks may have had `sret` written in any predecessor.
        let mut block_writes = vec![false; f.blocks.len()];
        for &bb in rpo {
            for &v in &f.blocks[bb.index()].insts {
                let r = f.inst(v);
                if r.is_dead() {
                    continue;
                }
                let writes = match r.op {
                    Opcode::Store => sret_addrs.contains_key(&ValueId(r.a)),
                    Opcode::CopyBytes => f
                        .extra_slice(r.a, r.b)
                        .first()
                        .is_some_and(|&d| sret_addrs.contains_key(&ValueId(d))),
                    _ => false,
                };
                if writes {
                    block_writes[bb.index()] = true;
                    break;
                }
            }
        }
        let mut sret_live_in = vec![false; f.blocks.len()];
        let mut changed = true;
        while changed {
            changed = false;
            for &bb in rpo {
                let out_written = sret_live_in[bb.index()] || block_writes[bb.index()];
                if !out_written {
                    continue;
                }
                for_each_term_succ(&f.blocks[bb.index()].term, |succ| {
                    if !sret_live_in[succ.index()] {
                        sret_live_in[succ.index()] = true;
                        changed = true;
                    }
                });
            }
        }

        // Analyze each returning block independently.
        for &bb in rpo {
            let block = &f.blocks[bb.index()];
            if !matches!(block.term, Terminator::Return(_)) {
                continue;
            }
            // Bail out on this block if it reads back from `sret`.
            let reads_sret = block.insts.iter().any(|&v| {
                let r = f.inst(v);
                !r.is_dead() && r.op == Opcode::Load && sret_addrs.contains_key(&ValueId(r.a))
            });
            if reads_sret {
                continue;
            }

            use WideCalleeWord as Word;
            let initial = if sret_live_in[bb.index()] { Word::Mem } else { Word::Uninit };
            let mut words = vec![initial; words_n];
            let mut stores = Vec::new();
            let mut copies = Vec::new();
            let mut has_copy_word = false;
            for &v in &block.insts {
                let r = f.inst(v);
                if r.is_dead() {
                    continue;
                }
                if r.op == Opcode::Store
                    && let Some(&base_off) = sret_addrs.get(&ValueId(r.a))
                {
                    let Some(offset) = base_off.checked_add(r.aux) else {
                        words.fill(Word::Mem);
                        break;
                    };
                    let val = ValueId(r.b);
                    let ty = f.ty(val);
                    let size = f.types.size_align(ty).map_or(8, |s| s.size);
                    if size == 0 {
                        continue;
                    }
                    let Some(end) = u64::from(offset).checked_add(size)
                        .filter(|&end| end <= u64::from(bytes))
                    else {
                        words.fill(Word::Mem);
                        break;
                    };
                    let first = (offset / 8) as usize;
                    let range = first..end.div_ceil(8) as usize;
                    let whole = matches!(size, 8 | 16) && offset % 8 == 0;
                    // A partial write can supply a whole result register only
                    // if its remaining bytes are uninitialized on this path.
                    let partial = matches!(size, 1 | 2 | 4) && range.len() == 1
                        && matches!(words[first], Word::Uninit);
                    if (whole || partial) && self.float_bits_of_ty(ty).is_none()
                        && self.vec_class_of_ty(ty).is_none()
                    {
                        for k in range.clone() {
                            words[k] = Word::Val {
                                val,
                                high: k != first,
                                shift: (offset % 8 * 8) as u8,
                            };
                        }
                        stores.push((v, range));
                    } else {
                        words[range].fill(Word::Mem);
                    }
                    continue;
                }
                if r.op == Opcode::CopyBytes {
                    let sl = f.extra_slice(r.a, r.b);
                    if sl.len() >= 3
                        && let Some(&base_off) = sret_addrs.get(&ValueId(sl[0]))
                    {
                        if r.aux == 1
                            && base_off % 8 == 0
                            && let Some(n_bytes) = scalar_const_u64(f, ValueId(sl[2]))
                            && n_bytes > 0
                            && n_bytes % 8 == 0
                            && n_bytes <= u64::from(bytes.saturating_sub(base_off))
                        {
                            let src_ptr = ValueId(sl[1]);
                            let w0 = (base_off / 8) as usize;
                            let wn = (n_bytes / 8) as usize;
                            copies.push((v, w0..w0 + wn));
                            for j in 0..wn {
                                words[w0 + j] = Word::CopyWord {
                                    src_ptr,
                                    src_off: (j * 8) as i32,
                                    copy_inst: v,
                                };
                            }
                            has_copy_word = true;
                        } else {
                            words.fill(Word::Mem);
                        }
                        continue;
                    }
                }
                // These loads execute at the return, not the original copy.
                // Honor the same lifetime, trap and ordering barriers as DAG folding.
                if has_copy_word && (r.op == Opcode::Store || r.blocks_load_motion()) {
                    for word in &mut words {
                        if matches!(word, Word::CopyWord { .. }) {
                            *word = Word::Mem;
                        }
                    }
                    has_copy_word = false;
                }
            }

            // Keep the entire copy if even one lane was overwritten. The
            // surviving lanes must then read their saved snapshot in memory.
            for (v, range) in copies {
                let from_copy = |w: &Word| matches!(w, Word::CopyWord { copy_inst, .. } if *copy_inst == v);
                let lanes = &mut words[range];
                if lanes.iter().all(from_copy) {
                    self.wide_edges.callee_skipped_writes.insert(v);
                } else {
                    for w in lanes.iter_mut().filter(|w| from_copy(w)) {
                        *w = Word::Mem;
                    }
                }
            }
            // A two-word store is indivisible. A partial overwrite of
            // either lane can still need the original bytes in memory.
            for (v, range) in stores {
                if words[range].iter().all(|w| !matches!(w, Word::Mem)) {
                    self.wide_edges.callee_skipped_writes.insert(v);
                }
            }
            if words.iter().any(|w| !matches!(w, Word::Mem)) {
                self.wide_edges.callee_rets.insert(bb, words);
            }
        }

        // A projected address needs no backing buffer if its entire use
        // chain consists of pure projections and forwarded stores. Require
        // the usual whole-result return and no other consumer on any edge.
        // Keep bulk copies out of this case: caller-side forwarding may
        // independently be planning the source of such a copy.
        let edges = &self.wide_edges;
        let direct = if sret_addrs.len() == 1 {
            inst_users[sret_param.index()]
                .iter()
                .all(|v| edges.callee_skipped_writes.contains(v))
        } else {
            !kfrc_cfg_ir::PassEnv::get().is_disabled("wide_dead_fields")
                && sret_addrs.keys().all(|&p| {
                    !f.inst(p).is_pinned() && inst_users[p.index()].iter().all(|u| {
                        sret_addrs.contains_key(u)
                            || (f.inst(*u).op == Opcode::Store
                                && edges.callee_skipped_writes.contains(u))
                    })
                })
                && rpo.iter().all(|&bb| {
                    !matches!(f.blocks[bb.index()].term, Terminator::Return(ret) if ret != Some(sret_param))
                })
        };
        if direct && rpo.iter().all(|&bb| {
            !matches!(f.blocks[bb.index()].term, Terminator::Return(_))
                || edges.callee_rets.get(&bb).is_some_and(|plan| {
                    plan.iter().all(|w| !matches!(w, WideCalleeWord::Mem))
                })
        }) {
            self.wide_edges.direct_sret = true;
            self.wide_edges.dead_addrs.extend(
                sret_addrs.keys().copied().filter(|&p| p != sret_param),
            );
        }
    }
}
