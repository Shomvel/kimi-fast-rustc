use super::*;

impl<'a> IselCtx<'a> {
    /// Emit a comparison (`CmpMI`, `CmpRM`, `CmpRI`, or `CmpRR`), folding a single-use
    /// same-block 4B/8B `Load` directly into the memory operand whenever eligible!
    pub(super) fn emit_cmp(
        &mut self,
        cmp_v: ValueId,
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let crec = self.func.inst(cmp_v);
        let lhs_id = ValueId(crec.a);
        let rhs_id = ValueId(crec.b);
        let is_32 = self.is_32_cmp(self.func.ty(lhs_id), crec.is_signed());
        if let Some((load_v, mem_is_lhs)) = fused_load {
            let lrec = self.func.inst(load_v);
            let mem = self.select_mem_op(ValueId(lrec.a), lrec.aux as i32);
            if mem_is_lhs {
                if let Some(imm) = self.const_i32(rhs_id) {
                    out.push(MInst::CmpMI { mem, imm, is_32 });
                } else {
                    let rhs = self.vreg_of(rhs_id);
                    out.push(MInst::CmpRM {
                        reg: Reg::Virt(rhs),
                        mem,
                        mem_is_lhs: true,
                        is_32,
                    });
                }
            } else {
                let lhs = self.vreg_of(lhs_id);
                out.push(MInst::CmpRM {
                    reg: Reg::Virt(lhs),
                    mem,
                    mem_is_lhs: false,
                    is_32,
                });
            }
            return;
        }
        let lhs = self.vreg_of(lhs_id);
        if let Some(imm) = self.const_i32(rhs_id) {
            out.push(MInst::CmpRI {
                lhs: Reg::Virt(lhs),
                imm,
                is_32,
            });
        } else {
            let rhs = self.vreg_of(rhs_id);
            out.push(MInst::CmpRR {
                lhs: Reg::Virt(lhs),
                rhs: Reg::Virt(rhs),
                is_32,
            });
        }
    }

    /// Lower `Select(Cmp(a, b), t, e)` directly into `Cmp(a, b) + CMov(cc, t, e)` without
    /// materializing the intermediate boolean (`setcc` + `test`)!
    pub(super) fn lower_fused_select(
        &mut self,
        sel_v: ValueId,
        cmp_v: ValueId,
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let srec = self.func.inst(sel_v);
        let crec = self.func.inst(cmp_v);
        self.emit_cmp(cmp_v, fused_load, out);
        let cc = binop_to_cc(decode_binop(crec.aux), crec.is_signed()).unwrap();
        let dst = self.vreg_of(sel_v);
        let t_id = ValueId(srec.a);
        let e_id = ValueId(srec.b);
        if let (Some(tc), Some(ec)) = (self.const_i32(t_id), self.const_i32(e_id)) {
            if tc == 1 && ec == 0 {
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc,
                });
                return;
            }
            if tc == 0 && ec == 1 {
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc: cc.invert(),
                });
                return;
            }
        }
        let t = self.vreg_of(t_id);
        let e = self.vreg_of(e_id);
        let is_32_val = matches!(
            self.func.scalar_int_info(self.func.ty(sel_v)),
            Some((32, _))
        ) || matches!(
            self.func.scalar_int_info(self.func.ty(sel_v)),
            Some((bits, false)) if bits <= 32
        );
        out.push(MInst::CMov {
            dst: Reg::Virt(dst),
            cc,
            src: Reg::Virt(t),
            fallback: Reg::Virt(e),
            is_32: is_32_val,
        });
    }

    pub(super) fn is_32_alu(&self, ty: kfrc_body::TyId, alu: AluOp) -> bool {
        match self.func.scalar_int_info(ty) {
            Some((32, _)) => true,
            Some((bits, false)) if bits <= 32 => alu != AluOp::Sar,
            _ => false,
        }
    }

    pub(super) fn is_32_cmp(&self, ty: kfrc_body::TyId, signed_cmp: bool) -> bool {
        match self.func.scalar_int_info(ty) {
            Some((32, _)) => true,
            Some((bits, false)) if bits <= 32 && !signed_cmp => true,
            _ => false,
        }
    }

    /// Addressing-mode folding: recursively fuses `SlotAddr`, `FieldAddr`, `Copy`, `PtrToPtr`/`Transmute`,
    /// and `IndexAddr` directly into native x86-64 `[base + idx*scale + disp]` memory operands!
    pub(super) fn select_mem_op(&mut self, mut addr: ValueId, mut extra_disp: i32) -> MemOp {
        for _ in 0..8 {
            let arec = self.func.inst(addr);
            match arec.op {
                Opcode::Copy => {
                    addr = ValueId(arec.a);
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(arec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    addr = ValueId(arec.a);
                }
                Opcode::FieldAddr => {
                    if let Ok(aux_i32) = i32::try_from(arec.aux)
                        && let Some(next_disp) = extra_disp.checked_add(aux_i32)
                    {
                        extra_disp = next_disp;
                        addr = ValueId(arec.a);
                    } else {
                        break;
                    }
                }
                Opcode::BinOp => {
                    let bop = decode_binop(arec.aux);
                    let delta_and_base = match bop {
                        BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                            if let Some(k) = self.const_i32(ValueId(arec.b)) {
                                Some((k, ValueId(arec.a)))
                            } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                                && let Some(k) = self.const_i32(ValueId(arec.a))
                            {
                                Some((k, ValueId(arec.b)))
                            } else {
                                None
                            }
                        }
                        BinaryOp::Sub | BinaryOp::SubUnchecked => self
                            .const_i32(ValueId(arec.b))
                            .and_then(|k| k.checked_neg().map(|nk| (nk, ValueId(arec.a)))),
                        _ => None,
                    };
                    if let Some((d, base_v)) = delta_and_base
                        && let Some(next_disp) = extra_disp.checked_add(d)
                    {
                        extra_disp = next_disp;
                        addr = base_v;
                        continue;
                    }
                    break;
                }
                Opcode::SlotAddr => {
                    let off = self.slot_offsets[arec.aux as usize];
                    if let Some(disp) = off.checked_add(extra_disp) {
                        return MemOp::base_disp(Reg::Phys(PReg::Rbp), disp);
                    }
                    break;
                }
                Opcode::IndexAddr if matches!(arec.aux, 1 | 2 | 4 | 8) => {
                    let stride = arec.aux as i32;
                    let idx_id = ValueId(arec.b);
                    // Fold constant index `IndexAddr(base, Const(k), stride)` directly into disp!
                    if let Some(k) = self.const_i32(idx_id)
                        && let Some(scaled) = k.checked_mul(stride)
                        && let Some(next_disp) = extra_disp.checked_add(scaled)
                    {
                        extra_disp = next_disp;
                        addr = ValueId(arec.a);
                        continue;
                    }
                    // Fold `IndexAddr(base, idx +/- Const(k), stride)` into `[base + idx*stride +/- k*stride]`!
                    let irec = self.func.inst(idx_id);
                    let mut final_idx = idx_id;
                    if irec.op == Opcode::BinOp
                        && let Some(k) = self.const_i32(ValueId(irec.b))
                    {
                        let op = decode_binop(irec.aux);
                        let delta = match op {
                            BinaryOp::Add | BinaryOp::AddUnchecked => k.checked_mul(stride),
                            BinaryOp::Sub | BinaryOp::SubUnchecked => {
                                k.checked_neg().and_then(|nk| nk.checked_mul(stride))
                            }
                            _ => None,
                        };
                        if let Some(d) = delta
                            && let Some(next_disp) = extra_disp.checked_add(d)
                        {
                            extra_disp = next_disp;
                            final_idx = ValueId(irec.a);
                        }
                    }
                    let base = self.vreg_of(ValueId(arec.a));
                    let idx = self.vreg_of(final_idx);
                    return MemOp {
                        base: Reg::Virt(base),
                        index: Some((Reg::Virt(idx), arec.aux as u8)),
                        disp: extra_disp,
                    };
                }
                _ => break,
            }
        }
        let base = self.vreg_of(addr);
        MemOp::base_disp(Reg::Virt(base), extra_disp)
    }

    pub(super) fn slot_info_of(&self, addr: ValueId) -> Option<(usize, i32)> {
        let mut cur = addr;
        let mut off = 0i32;
        for _ in 0..4 {
            let rec = self.func.inst(cur);
            match rec.op {
                Opcode::Copy => cur = ValueId(rec.a),
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => cur = ValueId(rec.a),
                Opcode::FieldAddr => {
                    off = off.checked_add(rec.aux as i32)?;
                    cur = ValueId(rec.a);
                }
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    let base = *self.slot_offsets.get(si)?;
                    return Some((si, base.checked_add(off)?));
                }
                _ => return None,
            }
        }
        None
    }

    pub(super) fn flush_all_vec_slots(&mut self, out: &mut Vec<MInst>) {
        if self.vec_slots.is_empty() {
            return;
        }
        for e in self.vec_slots.drain(..) {
            let dead = self
                .slot_dead_at_block_exit
                .get(e.slot_id)
                .copied()
                .unwrap_or(false)
                && self
                    .vec_slot_last_use
                    .get(&e.slot_id)
                    .is_none_or(|&last| self.xmm_cur_pos > last);
            if e.dirty && !dead {
                out.push(MInst::StoreVecWide {
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), e.slot_offset),
                    reg: e.reg,
                    is_512: e.is_512,
                });
            }
        }
    }

    pub(super) fn flush_vec_slots_at_exit(&mut self, out: &mut Vec<MInst>) {
        if self.vec_slots.is_empty() {
            return;
        }
        for e in self.vec_slots.drain(..) {
            if e.dirty && !self.slot_dead_at_block_exit.get(e.slot_id).copied().unwrap_or(false) {
                out.push(MInst::StoreVecWide {
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), e.slot_offset),
                    reg: e.reg,
                    is_512: e.is_512,
                });
            }
        }
    }

    pub(super) fn flush_escaped_vec_slots(&mut self, out: &mut Vec<MInst>, invalidate: bool) {
        if self.vec_slots.is_empty() {
            return;
        }
        let mut i = 0;
        while i < self.vec_slots.len() {
            let e = self.vec_slots[i];
            if e.is_escaped {
                if e.dirty {
                    out.push(MInst::StoreVecWide {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), e.slot_offset),
                        reg: e.reg,
                        is_512: e.is_512,
                    });
                    self.vec_slots[i].dirty = false;
                }
                if invalidate {
                    self.vec_slots.swap_remove(i);
                    continue;
                }
            }
            i += 1;
        }
    }

    pub(super) fn flush_overlapping_vec_slots(&mut self, slot_off: i32, bytes: i32, out: &mut Vec<MInst>) {
        let end = slot_off + bytes;
        let mut i = 0;
        while i < self.vec_slots.len() {
            let e = self.vec_slots[i];
            let e_bytes = if e.is_512 { 64 } else { 32 };
            let e_end = e.slot_offset + e_bytes;
            if slot_off < e_end && e.slot_offset < end {
                let removed = self.vec_slots.swap_remove(i);
                let dead = self
                    .slot_dead_at_block_exit
                    .get(removed.slot_id)
                    .copied()
                    .unwrap_or(false)
                    && self
                        .vec_slot_last_use
                        .get(&removed.slot_id)
                        .is_none_or(|&last| self.xmm_cur_pos > last);
                if removed.dirty && !dead {
                    out.push(MInst::StoreVecWide {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), removed.slot_offset),
                        reg: removed.reg,
                        is_512: removed.is_512,
                    });
                }
            } else {
                i += 1;
            }
        }
    }

    pub(super) fn pinned_vec_reg(&self, slot_id: usize, slot_offset: i32, is_512: bool) -> Option<u8> {
        let pi = self.cur_loop_vec_plan?;
        self.loop_vec_plans[pi]
            .slots
            .iter()
            .find(|s| s.slot_id == slot_id && s.slot_offset == slot_offset && s.is_512 == is_512)
            .map(|s| s.reg)
    }

    pub(super) fn pinned_ro_vec_reg(&self, mut addr: ValueId, is_512: bool) -> Option<u8> {
        let pi = self.cur_loop_vec_plan?;
        let ro_loads = &self.loop_vec_plans[pi].ro_loads;
        if ro_loads.is_empty() {
            return None;
        }
        let mut off: i32 = 0;
        for _ in 0..6 {
            if !addr.is_valid() || addr.index() >= self.func.insts.len() {
                break;
            }
            let r = self.func.inst(addr);
            match r.op {
                Opcode::Copy => addr = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    addr = ValueId(r.a);
                }
                Opcode::FieldAddr => {
                    if let Some(no) = off.checked_add(r.aux as i32) {
                        off = no;
                        addr = ValueId(r.a);
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        ro_loads
            .iter()
            .find(|ro| ro.base == addr && ro.byte_off == off && ro.is_512 == is_512)
            .map(|ro| ro.reg)
    }

    pub(super) fn cur_pinned_reg_mask(&self) -> u16 {
        self.cur_loop_vec_plan
            .map_or(0, |pi| self.loop_vec_plans[pi].reg_mask)
    }

    pub(super) fn alloc_vec_reg(&mut self, avoid_a: u8, avoid_b: u8, out: &mut Vec<MInst>) -> u8 {
        let pinned_mask = self.cur_pinned_reg_mask();
        // Allocatable pool: `ymm/zmm2..=15` (`0` and `1` reserved for scratch operands,
        // and any regs in `pinned_mask` reserved for cross-block loop-resident vector slots!).
        for r in 2..16u8 {
            if (pinned_mask & (1u16 << r)) == 0
                && r != avoid_a
                && r != avoid_b
                && !self.vec_slots.iter().any(|e| e.reg == r)
            {
                return r;
            }
        }
        // Prefer evicting a dead single-block temporary slot (0 spill!) before LRU live eviction.
        let is_dead_entry = |e: &VecCacheEntry| -> bool {
            self.slot_dead_at_block_exit
                .get(e.slot_id)
                .copied()
                .unwrap_or(false)
                && self
                    .vec_slot_last_use
                    .get(&e.slot_id)
                    .is_none_or(|&last| self.xmm_cur_pos > last)
        };
        let victim_idx = self
            .vec_slots
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                (pinned_mask & (1u16 << e.reg)) == 0
                    && e.reg != avoid_a
                    && e.reg != avoid_b
                    && is_dead_entry(e)
            })
            .min_by_key(|(_, e)| e.lru)
            .map(|(i, _)| i)
            .or_else(|| {
                self.vec_slots
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        (pinned_mask & (1u16 << e.reg)) == 0
                            && e.reg != avoid_a
                            && e.reg != avoid_b
                    })
                    .min_by_key(|(_, e)| e.lru)
                    .map(|(i, _)| i)
            })
            .unwrap_or(0);
        let victim = self.vec_slots.swap_remove(victim_idx);
        if victim.dirty && !is_dead_entry(&victim) {
            out.push(MInst::StoreVecWide {
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), victim.slot_offset),
                reg: victim.reg,
                is_512: victim.is_512,
            });
        }
        victim.reg
    }

    pub(super) fn load_vec_operand(
        &mut self,
        addr: ValueId,
        is_512: bool,
        avoid: u8,
        fallback_reg: u8,
        out: &mut Vec<MInst>,
    ) -> u8 {
        self.vec_lru = self.vec_lru.wrapping_add(1);
        let bytes = if is_512 { 64 } else { 32 };
        if let Some((si, so)) = self.slot_info_of(addr) {
            if let Some(pr) = self.pinned_vec_reg(si, so, is_512) {
                return pr;
            }
            if let Some(e) = self
                .vec_slots
                .iter_mut()
                .find(|e| e.slot_offset == so && e.is_512 == is_512)
            {
                e.lru = self.vec_lru;
                return e.reg;
            }
            self.flush_overlapping_vec_slots(so, bytes, out);
            let r = self.alloc_vec_reg(avoid, 255, out);
            out.push(MInst::LoadVecWide {
                reg: r,
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), so),
                is_512,
            });
            self.vec_slots.push(VecCacheEntry {
                slot_id: si,
                slot_offset: so,
                reg: r,
                is_512,
                is_escaped: self.slot_escaped.get(si).copied().unwrap_or(true),
                dirty: false,
                lru: self.vec_lru,
            });
            return r;
        }
        if let Some(pr) = self.pinned_ro_vec_reg(addr, is_512) {
            return pr;
        }
        // External / non-slot pointer: check for immutable all-zero `.rodata` vector constant
        // (e.g. `_mm256_setzero_si256()`) and emit zero-latency `vpxor reg, reg, reg` instead
        // of `lea rodata(%rip), %r11; vmovdqu (%r11), %ymm`!
        if self.is_zero_rodata_vec(addr, bytes as usize) {
            out.push(MInst::SimdWideXmm {
                op: Simd128Op::BitXor,
                dst: fallback_reg,
                lhs: fallback_reg,
                rhs: fallback_reg,
                rhs_mem: None,
                is_512,
                bitmask_dst: None,
            });
            return fallback_reg;
        }
        // External / non-slot pointer: flush ONLY dirty escaped cached slots!
        self.flush_escaped_vec_slots(out, false);
        let mem = self.select_mem_op(addr, 0);
        out.push(MInst::LoadVecWide {
            reg: fallback_reg,
            mem,
            is_512,
        });
        fallback_reg
    }

    fn is_zero_rodata_vec(&self, mut addr: ValueId, req_bytes: usize) -> bool {
        if self.func.data_objects.is_empty() {
            return false;
        }
        let mut total_off = 0i64;
        for _ in 0..8 {
            if !addr.is_valid() || addr.index() >= self.func.insts.len() {
                return false;
            }
            let rec = self.func.inst(addr);
            match rec.op {
                Opcode::Copy => addr = ValueId(rec.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    addr = ValueId(rec.a);
                }
                Opcode::FieldAddr => {
                    total_off = total_off.saturating_add(i64::from(rec.aux));
                    addr = ValueId(rec.a);
                }
                Opcode::SymbolAddr => {
                    let Some(sym) = self.func.symbols.get(rec.aux as usize) else {
                        return false;
                    };
                    return self.check_zero_rodata_sym(sym, total_off, req_bytes);
                }
                Opcode::Const => {
                    let Some(&ConstData::SymbolAddress { symbol, addend }) =
                        self.func.consts.get(rec.aux as usize)
                    else {
                        return false;
                    };
                    let Some(sym) = self.func.symbols.get(symbol.index()) else {
                        return false;
                    };
                    return self.check_zero_rodata_sym(
                        sym,
                        total_off.saturating_add(addend),
                        req_bytes,
                    );
                }
                _ => return false,
            }
        }
        false
    }

    fn check_zero_rodata_sym(&self, sym: &str, byte_off: i64, req_bytes: usize) -> bool {
        if byte_off < 0 {
            return false;
        }
        let off = byte_off as usize;
        let Some(obj) = self
            .func
            .data_objects
            .iter()
            .find(|o| o.symbol == sym && !o.writable && !o.thread_local)
        else {
            return false;
        };
        let Some(end) = off.checked_add(req_bytes) else {
            return false;
        };
        if end > obj.bytes.len() || !obj.relocations.is_empty() {
            return false;
        }
        obj.bytes[off..end].iter().all(|&b| b == 0)
    }

    pub(super) fn lower_vec_wide_copy(
        &mut self,
        dst_id: ValueId,
        src_id: ValueId,
        is_512: bool,
        out: &mut Vec<MInst>,
    ) {
        self.invalidate_xmm_cache();
        let bytes = if is_512 { 64 } else { 32 };
        // Direct external-load-into-slot-reg fast path (eliminates redundant `vmovdqa64`!):
        if self.slot_info_of(src_id).is_none()
            && self.pinned_ro_vec_reg(src_id, is_512).is_none()
            && let Some((dsi, dso)) = self.slot_info_of(dst_id)
        {
            let is_zero_const = self.is_zero_rodata_vec(src_id, bytes as usize);
            let emit_load_or_zero = |isel: &mut Self, reg: u8, out: &mut Vec<MInst>| {
                if is_zero_const {
                    out.push(MInst::SimdWideXmm {
                        op: Simd128Op::BitXor,
                        dst: reg,
                        lhs: reg,
                        rhs: reg,
                        rhs_mem: None,
                        is_512,
                        bitmask_dst: None,
                    });
                } else {
                    isel.flush_escaped_vec_slots(out, false);
                    let mem = isel.select_mem_op(src_id, 0);
                    // Drop immediately preceding dead zero-init (`vpxor reg, reg, reg`) into
                    // the exact same register before `LoadVecWide`.
                    if let Some(&MInst::SimdWideXmm {
                        op: Simd128Op::BitXor,
                        dst: pd,
                        lhs: pl,
                        rhs: pr,
                        rhs_mem: None,
                        ..
                    }) = out.last()
                        && pd == reg
                        && pl == reg
                        && pr == reg
                    {
                        out.pop();
                    }
                    out.push(MInst::LoadVecWide { reg, mem, is_512 });
                }
            };
            if let Some(pr) = self.pinned_vec_reg(dsi, dso, is_512) {
                emit_load_or_zero(self, pr, out);
                return;
            }
            if let Some(idx) = self
                .vec_slots
                .iter()
                .position(|e| e.slot_offset == dso && e.is_512 == is_512)
            {
                let dr = self.vec_slots[idx].reg;
                emit_load_or_zero(self, dr, out);
                self.vec_lru = self.vec_lru.wrapping_add(1);
                self.vec_slots[idx].dirty = true;
                self.vec_slots[idx].lru = self.vec_lru;
                return;
            }
            self.flush_overlapping_vec_slots(dso, bytes, out);
            let dr = self.alloc_vec_reg(255, 255, out);
            emit_load_or_zero(self, dr, out);
            self.vec_lru = self.vec_lru.wrapping_add(1);
            self.vec_slots.push(VecCacheEntry {
                slot_id: dsi,
                slot_offset: dso,
                reg: dr,
                is_512,
                is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                dirty: true,
                lru: self.vec_lru,
            });
            return;
        }
        // P0-2: Last-use zero-`vmovdqa` register ownership transfer!
        // When copying `src_slot -> dst_slot` (both unpinned local slots of matching width) and
        // `src_slot` is unescaped, dead at block exit, and this instruction is its final use in the
        // block, rebind `src`'s live YMM/ZMM cache entry directly to `dst` with 0 emitted instructions!
        if let (Some((ssi, sso)), Some((dsi, dso))) =
            (self.slot_info_of(src_id), self.slot_info_of(dst_id))
            && sso != dso
            && self.pinned_vec_reg(ssi, sso, is_512).is_none()
            && self.pinned_vec_reg(dsi, dso, is_512).is_none()
            && self
                .slot_dead_at_block_exit
                .get(ssi)
                .copied()
                .unwrap_or(false)
            && self
                .vec_slot_last_use
                .get(&ssi)
                .is_some_and(|&lu| self.xmm_cur_pos >= lu)
            && let Some(sidx) = self
                .vec_slots
                .iter()
                .position(|e| e.slot_id == ssi && e.slot_offset == sso && e.is_512 == is_512 && !e.is_escaped)
        {
            let stolen_reg = self.vec_slots[sidx].reg;
            self.vec_slots.swap_remove(sidx);
            // Drop any stale exact entry for `dso` (it is about to be completely overwritten),
            // and flush any partial overlapping slots around `dso`.
            self.vec_slots
                .retain(|e| !(e.slot_offset == dso && e.is_512 == is_512));
            self.flush_overlapping_vec_slots(dso, bytes, out);
            self.vec_lru = self.vec_lru.wrapping_add(1);
            self.vec_slots.push(VecCacheEntry {
                slot_id: dsi,
                slot_offset: dso,
                reg: stolen_reg,
                is_512,
                is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                dirty: true,
                lru: self.vec_lru,
            });
            return;
        }
        let src_r = self.load_vec_operand(src_id, is_512, 255, 0, out);
        if let Some((dsi, dso)) = self.slot_info_of(dst_id) {
            if let Some(pr) = self.pinned_vec_reg(dsi, dso, is_512) {
                if pr != src_r {
                    out.push(MInst::MovVecWide {
                        dst: pr,
                        src: src_r,
                        is_512,
                    });
                }
                return;
            }
            if let Some(idx) = self
                .vec_slots
                .iter()
                .position(|e| e.slot_offset == dso && e.is_512 == is_512)
            {
                let dr = self.vec_slots[idx].reg;
                if dr != src_r {
                    out.push(MInst::MovVecWide {
                        dst: dr,
                        src: src_r,
                        is_512,
                    });
                }
                self.vec_lru = self.vec_lru.wrapping_add(1);
                self.vec_slots[idx].dirty = true;
                self.vec_slots[idx].lru = self.vec_lru;
                return;
            }
            self.flush_overlapping_vec_slots(dso, bytes, out);
            let dr = self.alloc_vec_reg(src_r, 255, out);
            out.push(MInst::MovVecWide {
                dst: dr,
                src: src_r,
                is_512,
            });
            self.vec_lru = self.vec_lru.wrapping_add(1);
            self.vec_slots.push(VecCacheEntry {
                slot_id: dsi,
                slot_offset: dso,
                reg: dr,
                is_512,
                is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                dirty: true,
                lru: self.vec_lru,
            });
        } else {
            // Writing to external pointer (e.g. `sret` or slice): flush/invalidate ONLY escaped slots.
            let mem = self.select_mem_op(dst_id, 0);
            out.push(MInst::StoreVecWide {
                mem,
                reg: src_r,
                is_512,
            });
            let dst_alias = self.func.ptr_access_alias(dst_id);
            if dst_alias.is_none() || dst_alias == AliasDomain::SHARED_UNKNOWN {
                self.flush_escaped_vec_slots(out, true);
            }
        }
    }

    pub(super) fn lower_simd_wide(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        self.invalidate_xmm_cache();
        let rec = self.func.inst(v);
        let (is_512, sop) = kfrc_cfg_ir::ir::decode_simd_wide(rec.aux);
        let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
        if sop.is_bitmask() {
            if let Some(&src_raw) = ops.first() {
                let src_r = self.load_vec_operand(ValueId(src_raw), is_512, 255, 0, out);
                let dst = self.vreg_of(v);
                out.push(MInst::SimdWideXmm {
                    op: sop,
                    dst: 0,
                    lhs: src_r,
                    rhs: 0,
                    rhs_mem: None,
                    is_512,
                    bitmask_dst: Some(Reg::Virt(dst)),
                });
            }
            return;
        }
        if sop == Simd128Op::Splat8 && !is_512 && ops.len() >= 2 {
            let dst_addr = ValueId(ops[0]);
            let mut cur_val = ValueId(ops[1]);
            for _ in 0..4 {
                let r = self.func.inst(cur_val);
                match r.op {
                    Opcode::Copy => cur_val = ValueId(r.a),
                    Opcode::Cast
                        if matches!(
                            decode_cast(r.aux),
                            CastKind::IntToInt | CastKind::Transmute
                        ) =>
                    {
                        cur_val = ValueId(r.a);
                    }
                    _ => break,
                }
            }
            let is_zero_splat = match self.func.fact(cur_val) {
                kfrc_cfg_ir::ir::ValueFact::Const(0) => true,
                _ => {
                    let r = self.func.inst(cur_val);
                    r.op == Opcode::Const
                        && matches!(self.func.consts.get(r.aux as usize), Some(ConstData::Scalar(0)))
                }
            };
            let src_reg = if is_zero_splat {
                Reg::Phys(PReg::Rax)
            } else {
                Reg::Virt(self.vreg_of(ValueId(ops[1])))
            };
            let emit_splat = |reg: u8, out: &mut Vec<MInst>| {
                if is_zero_splat {
                    out.push(MInst::SimdWideXmm {
                        op: Simd128Op::BitXor,
                        dst: reg,
                        lhs: reg,
                        rhs: reg,
                        rhs_mem: None,
                        is_512: false,
                        bitmask_dst: None,
                    });
                } else {
                    out.push(MInst::BroadcastVec256 { dst: reg, src: src_reg });
                }
            };
            if let Some((dsi, dso)) = self.slot_info_of(dst_addr) {
                if let Some(pr) = self.pinned_vec_reg(dsi, dso, false) {
                    emit_splat(pr, out);
                    return;
                }
                if let Some(idx) = self
                    .vec_slots
                    .iter()
                    .position(|e| e.slot_offset == dso && !e.is_512)
                {
                    let dr = self.vec_slots[idx].reg;
                    emit_splat(dr, out);
                    self.vec_lru = self.vec_lru.wrapping_add(1);
                    self.vec_slots[idx].dirty = true;
                    self.vec_slots[idx].lru = self.vec_lru;
                    return;
                }
                self.flush_overlapping_vec_slots(dso, 32, out);
                let dr = self.alloc_vec_reg(255, 255, out);
                emit_splat(dr, out);
                self.vec_lru = self.vec_lru.wrapping_add(1);
                self.vec_slots.push(VecCacheEntry {
                    slot_id: dsi,
                    slot_offset: dso,
                    reg: dr,
                    is_512: false,
                    is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                    dirty: true,
                    lru: self.vec_lru,
                });
            } else {
                emit_splat(0, out);
                let mem = self.select_mem_op(dst_addr, 0);
                out.push(MInst::StoreVecWide {
                    mem,
                    reg: 0,
                    is_512: false,
                });
                let dst_alias = self.func.ptr_access_alias(dst_addr);
                if dst_alias.is_none() || dst_alias == AliasDomain::SHARED_UNKNOWN {
                    self.flush_escaped_vec_slots(out, true);
                }
            }
            return;
        }
        if ops.len() < 3 {
            return;
        }
        let dst_addr = ValueId(ops[0]);
        let mut lhs_addr = ValueId(ops[1]);
        let mut rhs_addr = ValueId(ops[2]);
        let is_comm = matches!(
            sop,
            Simd128Op::BitAnd
                | Simd128Op::BitOr
                | Simd128Op::BitXor
                | Simd128Op::Add8
                | Simd128Op::Add16
                | Simd128Op::Add32
                | Simd128Op::Add64
                | Simd128Op::CmpEq8
                | Simd128Op::CmpEq16
                | Simd128Op::CmpEq32
                | Simd128Op::CmpEq64
                | Simd128Op::MinU8
                | Simd128Op::MaxU8
                | Simd128Op::MinS8
                | Simd128Op::MaxS8
        );
        // Fold external (non-slot) memory operand directly into VEX/EVEX `rhs_mem`!
        let can_fold_mem = !sop.is_unary_imm_shift()
            && !matches!(
                sop,
                Simd128Op::CmpLtS8
                    | Simd128Op::CmpLtS16
                    | Simd128Op::CmpLtS32
                    | Simd128Op::CmpGtU8
                    | Simd128Op::CmpLtU8
            );
        if can_fold_mem
            && is_comm
            && self.slot_info_of(lhs_addr).is_none()
            && self.pinned_ro_vec_reg(lhs_addr, is_512).is_none()
            && (self.slot_info_of(rhs_addr).is_some()
                || self.pinned_ro_vec_reg(rhs_addr, is_512).is_some())
        {
            std::mem::swap(&mut lhs_addr, &mut rhs_addr);
        }
        let lhs_r = self.load_vec_operand(lhs_addr, is_512, 255, 0, out);
        let (rhs_r, rhs_mem) = if sop.is_unary_imm_shift() {
            (lhs_r, None)
        } else if can_fold_mem
            && self.slot_info_of(rhs_addr).is_none()
            && self.pinned_ro_vec_reg(rhs_addr, is_512).is_none()
        {
            self.flush_escaped_vec_slots(out, false);
            (0u8, Some(self.select_mem_op(rhs_addr, 0)))
        } else {
            (self.load_vec_operand(rhs_addr, is_512, lhs_r, 1, out), None)
        };
        let bytes = if is_512 { 64 } else { 32 };
        if let Some((dsi, dso)) = self.slot_info_of(dst_addr) {
            if let Some(pr) = self.pinned_vec_reg(dsi, dso, is_512) {
                out.push(MInst::SimdWideXmm {
                    op: sop,
                    dst: pr,
                    lhs: lhs_r,
                    rhs: rhs_r,
                    rhs_mem,
                    is_512,
                    bitmask_dst: None,
                });
                return;
            }
            if let Some(idx) = self
                .vec_slots
                .iter()
                .position(|e| e.slot_offset == dso && e.is_512 == is_512)
            {
                let dr = self.vec_slots[idx].reg;
                out.push(MInst::SimdWideXmm {
                    op: sop,
                    dst: dr,
                    lhs: lhs_r,
                    rhs: rhs_r,
                    rhs_mem,
                    is_512,
                    bitmask_dst: None,
                });
                self.vec_lru = self.vec_lru.wrapping_add(1);
                self.vec_slots[idx].dirty = true;
                self.vec_slots[idx].lru = self.vec_lru;
                return;
            }
            self.flush_overlapping_vec_slots(dso, bytes, out);
            let dr = self.alloc_vec_reg(lhs_r, if rhs_mem.is_some() { 255 } else { rhs_r }, out);
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: dr,
                lhs: lhs_r,
                rhs: rhs_r,
                rhs_mem,
                is_512,
                bitmask_dst: None,
            });
            self.vec_lru = self.vec_lru.wrapping_add(1);
            self.vec_slots.push(VecCacheEntry {
                slot_id: dsi,
                slot_offset: dso,
                reg: dr,
                is_512,
                is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                dirty: true,
                lru: self.vec_lru,
            });
        } else {
            let dr = if matches!(sop, Simd128Op::CmpGtU8 | Simd128Op::CmpLtU8) {
                self.alloc_vec_reg(lhs_r, rhs_r, out)
            } else {
                0
            };
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: dr,
                lhs: lhs_r,
                rhs: rhs_r,
                rhs_mem,
                is_512,
                bitmask_dst: None,
            });
            let mem = self.select_mem_op(dst_addr, 0);
            out.push(MInst::StoreVecWide {
                mem,
                reg: dr,
                is_512,
            });
            let dst_alias = self.func.ptr_access_alias(dst_addr);
            if dst_alias.is_none() || dst_alias == AliasDomain::SHARED_UNKNOWN {
                self.flush_escaped_vec_slots(out, true);
            }
        }
    }

    pub(super) fn const_i32(&self, mut v: ValueId) -> Option<i32> {
        for _ in 0..4 {
            if let kfrc_cfg_ir::ir::ValueFact::Const(c) = self.func.fact(v) {
                return i32::try_from(c as i64).ok();
            }
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = self.func.consts[rec.aux as usize] {
                        return i32::try_from(c as i64).ok();
                    }
                    return None;
                }
                Opcode::Copy => {
                    v = ValueId(rec.a);
                }
                _ => return None,
            }
        }
        None
    }

    pub(super) fn const_u64(&self, mut v: ValueId) -> Option<u64> {
        for _ in 0..4 {
            if let kfrc_cfg_ir::ir::ValueFact::Const(c) = self.func.fact(v) {
                return Some(c);
            }
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = self.func.consts[rec.aux as usize]
                        && self.is_128_int(self.func.ty(v)).is_none()
                    {
                        return Some(c as u64);
                    }
                    return None;
                }
                Opcode::Copy => {
                    v = ValueId(rec.a);
                }
                _ => return None,
            }
        }
        None
    }

    /// Granlund-Montgomery exact constant unsigned division & remainder strength reduction
    /// for `u8`/`u16`/`u32`/`u64` (eliminates slow 30–90 cycle hardware `div` instructions,
    /// e.g., `adler2` `% 65521`, `itoa`/`ryu` `/ 10`, `fastrand`, `hashbrown`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_lower_unsigned_const_div_rem(
        &mut self,
        dst: VReg,
        lhs: VReg,
        d: u64,
        bits: u8,
        is_rem: bool,
        _ty: kfrc_body::TyId,
        out: &mut Vec<MInst>,
    ) -> bool {
        if d == 0 || bits > 64 {
            return false;
        }
        let x = if bits < 64 {
            self.emit_mask_bits(lhs, bits, out)
        } else {
            lhs
        };
        if d == 1 {
            if is_rem {
                out.push(MInst::MovImm {
                    dst: Reg::Virt(dst),
                    imm: 0,
                });
            } else {
                out.push(MInst::Mov {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(x),
                });
            }
            return true;
        }
        // Wave E4: Reuse cached quotient `q = x / d` within the same basic block so adjacent
        // `x % d` and `x / d` (e.g. `itoa`/`ryu`) execute ONE magic multiply instead of two!
        if !d.is_power_of_two()
            && let Some(&cached_q) = self.const_div_cache.get(&(lhs, d, bits))
        {
            if is_rem {
                let prod = self.alloc_vreg();
                if let Ok(d32) = i32::try_from(d) {
                    out.push(MInst::AluRI {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(cached_q),
                        imm: d32,
                        is_32: bits <= 32,
                    });
                } else {
                    let dv = self.alloc_vreg();
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dv),
                        imm: d as i64,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(cached_q),
                        rhs: Reg::Virt(dv),
                        is_32: false,
                    });
                }
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(prod),
                    is_32: bits <= 32,
                });
            } else {
                out.push(MInst::Mov {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(cached_q),
                });
            }
            return true;
        }
        if d.is_power_of_two() {
            if is_rem {
                let mask = d - 1;
                if let Ok(imm32) = i32::try_from(mask) {
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(x),
                        imm: imm32,
                        is_32: bits <= 32,
                    });
                } else {
                    let mv = self.alloc_vreg();
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(mv),
                        imm: mask as i64,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(x),
                        rhs: Reg::Virt(mv),
                        is_32: false,
                    });
                }
            } else {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(x),
                    imm: d.trailing_zeros() as i32,
                    is_32: bits <= 32,
                });
            }
            return true;
        }

        // Helper: emit `x - q * d` into `dst`.
        let emit_rem_from_q = |this: &mut Self, q: VReg, x_reg: VReg, d_val: u64, is_32: bool, out: &mut Vec<MInst>| {
            let prod = this.alloc_vreg();
            if let Ok(imm32) = i32::try_from(d_val) {
                out.push(MInst::AluRI {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(q),
                    imm: imm32,
                    is_32,
                });
            } else {
                let dv = this.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(dv),
                    imm: d_val as i64,
                });
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(q),
                    rhs: Reg::Virt(dv),
                    is_32,
                });
            }
            out.push(MInst::AluRR {
                op: AluOp::Sub,
                dst: Reg::Virt(dst),
                lhs: Reg::Virt(x_reg),
                rhs: Reg::Virt(prod),
                is_32,
            });
        };

        if bits <= 32 {
            let max_x = if bits == 32 {
                u64::from(u32::MAX)
            } else {
                (1u64 << bits) - 1
            };
            if d > max_x {
                if is_rem {
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(x),
                    });
                } else {
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dst),
                        imm: 0,
                    });
                }
                return true;
            }
            let d32 = d as u32;
            let l = d32.ilog2();
            let q_max = u128::from(max_x / d);
            let shift1 = 32 + l;
            let m1 = ((1u128 << shift1) + u128::from(d32 - 1)) / u128::from(d32);
            let e1 = m1 * u128::from(d32) - (1u128 << shift1);
            let q_reg = if is_rem { self.alloc_vreg() } else { dst };
            if (q_max + 1) * e1 < m1 && m1 <= (1u128 << 32) {
                // Fast 2-instruction 64-bit multiply + shift (`q = (x * m1) >> shift1`).
                let mv = self.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(mv),
                    imm: m1 as u64 as i64,
                });
                let prod = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(mv),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(prod),
                    imm: shift1 as i32,
                    is_32: false,
                });
            } else {
                // Universal exact 64-bit multiply-add-shift (zero overflow because `x + t < 2^33`):
                // `t = (x * m_lo) >> 32; q = (x + t) >> (l + 1)`.
                let shift2 = 33 + l;
                let m2 = ((1u128 << shift2) + u128::from(d32 - 1)) / u128::from(d32);
                let m_lo = (m2 - (1u128 << 32)) as u64;
                let mv = self.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(mv),
                    imm: m_lo as i64,
                });
                let prod = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(mv),
                    is_32: false,
                });
                let t = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(t),
                    lhs: Reg::Virt(prod),
                    imm: 32,
                    is_32: false,
                });
                let sum = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Add,
                    dst: Reg::Virt(sum),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(t),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(sum),
                    imm: (l + 1) as i32,
                    is_32: false,
                });
            }
            self.const_div_cache.insert((lhs, d, bits), q_reg);
            if is_rem {
                emit_rem_from_q(self, q_reg, x, d, true, out);
            }
            return true;
        }

        // 64-bit unsigned constant division/remainder:
        let l = d.ilog2();
        if l >= 63 {
            // `d > 2^63` -> `q = (x >= d) as u64`, `rem = if x >= d { x - d } else { x }`.
            let dv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(dv),
                imm: d as i64,
            });
            if !is_rem {
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ae,
                });
            } else {
                let sub_v = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(sub_v),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ae,
                    src: Reg::Virt(sub_v),
                    fallback: Reg::Virt(x),
                    is_32: false,
                });
            }
            return true;
        }

        let q_max = u128::from(u64::MAX / d);
        let shift1 = 64 + l;
        let m1 = ((1u128 << shift1) + u128::from(d - 1)) / u128::from(d);
        let e1 = m1 * u128::from(d) - (1u128 << shift1);
        let q_reg = if is_rem { self.alloc_vreg() } else { dst };
        if (q_max + 1) * e1 < m1 && m1 <= u128::from(u64::MAX) {
            let mv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(mv),
                imm: m1 as u64 as i64,
            });
            let hi = if l == 0 { q_reg } else { self.alloc_vreg() };
            out.push(MInst::MulHi {
                dst: Reg::Virt(hi),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            if l > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(hi),
                    imm: l as i32,
                    is_32: false,
                });
            }
        } else {
            let shift2 = 65 + l;
            let m2 = ((1u128 << shift2) + u128::from(d - 1)) / u128::from(d);
            let m_lo = (m2 - (1u128 << 64)) as u64;
            let mv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(mv),
                imm: m_lo as i64,
            });
            let t = self.alloc_vreg();
            out.push(MInst::MulHi {
                dst: Reg::Virt(t),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            let diff = self.alloc_vreg();
            out.push(MInst::AluRR {
                op: AluOp::Sub,
                dst: Reg::Virt(diff),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(t),
                is_32: false,
            });
            let half = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Shr,
                dst: Reg::Virt(half),
                lhs: Reg::Virt(diff),
                imm: 1,
                is_32: false,
            });
            let sum = if l == 0 { q_reg } else { self.alloc_vreg() };
            out.push(MInst::AluRR {
                op: AluOp::Add,
                dst: Reg::Virt(sum),
                lhs: Reg::Virt(t),
                rhs: Reg::Virt(half),
                is_32: false,
            });
            if l > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(sum),
                    imm: l as i32,
                    is_32: false,
                });
            }
        }
        self.const_div_cache.insert((lhs, d, bits), q_reg);
        if is_rem {
            emit_rem_from_q(self, q_reg, x, d, false, out);
        }
        true
    }
}
