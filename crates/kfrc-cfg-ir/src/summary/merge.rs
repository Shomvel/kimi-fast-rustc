//! Parameterized Safe Function Merging (`MergeFunctions`, Issue #24 P1.2).

use std::hash::{Hash, Hasher};

use kfrc_body::fx_hash::{FxHasher, HashMap};
use kfrc_body::{PassMode, TyId, TypeOracle, TypeShape};

use crate::ir::{CallingConv, Function, Opcode, Terminator, ValueFact};
use super::mem_access_bytes;

#[cfg(test)]
mod tests;

/// Output of Parameterized Safe Function Merging (`MergeFunctions`, Issue #24 P1.2).
pub struct MergedGroup {
    pub helper: Function,
    /// `(wrapper_symbol, wrapper_function, optional_rodata_descriptor_object)`
    pub wrappers: Vec<(String, Function, Option<kfrc_body::DataObject>)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HoleValue {
    Scalar(u128),
    /// Unified symbol-address hole covering both `Opcode::SymbolAddr` (`addend = 0`) and
    /// `Opcode::Const(ConstData::SymbolAddress { symbol, addend })` (e.g. `core::panic::Location`).
    SymAddr(String, i64),
}

struct CanonView<'a> {
    func: &'a Function,
    rpo: Vec<crate::ir::BlockId>,
    block_map: Vec<u32>,
    live_insts: Vec<Vec<crate::ir::ValueId>>,
    id_map: Vec<u32>,
    slot_map: Vec<u32>,
    live_slots: Vec<(u32, u32, bool)>,
    abi_arg_regs: usize,
    total_live: usize,
}

impl<'a> CanonView<'a> {
    fn build(func: &'a Function) -> Option<Self> {
        if !matches!(
            func.calling_conv,
            CallingConv::SysV | CallingConv::ColdPreserveMost
        ) || func.abi.c_variadic
            || func.blocks.is_empty()
        {
            return None;
        }
        let mut abi_arg_regs = 0usize;
        for (i, _) in func.param_values.iter().enumerate() {
            match func.abi.args.get(i).copied().unwrap_or(PassMode::Direct) {
                PassMode::Ignore
                | PassMode::Vector { .. }
                | PassMode::IndirectOnStack => {}
                PassMode::DirectScalar(s) if s.is_float => {}
                PassMode::Pair | PassMode::ScalarPair(_) => abi_arg_regs += 2,
                _ => abi_arg_regs += 1,
            }
        }
        let rpo = func.compute_rpo();
        if rpo.is_empty() {
            return None;
        }
        let mut block_map = vec![u32::MAX; func.blocks.len()];
        for (ri, &bb) in rpo.iter().enumerate() {
            block_map[bb.index()] = ri as u32;
        }
        let mut id_map = vec![u32::MAX; func.num_insts()];
        let mut next_id = 0u32;
        for &p in &func.param_values {
            id_map[p.index()] = next_id;
            next_id += 1;
        }
        let mut slot_map = vec![u32::MAX; func.slots.len()];
        let mut live_slots: Vec<(u32, u32, bool)> = Vec::new();
        let mut live_insts = Vec::with_capacity(rpo.len());
        let mut total_live = 0usize;
        for &bb in &rpo {
            let blk = &func.blocks[bb.index()];
            for &bp in &blk.params {
                id_map[bp.index()] = next_id;
                next_id += 1;
            }
            let mut bl = Vec::with_capacity(blk.insts.len());
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                if rec.op == Opcode::Call
                    && func.callees[rec.aux as usize].symbol == func.symbol
                {
                    // Skip directly recursive functions.
                    return None;
                }
                if rec.op == Opcode::SlotAddr {
                    let si = rec.aux as usize;
                    if si < func.slots.len() && slot_map[si] == u32::MAX {
                        let s = &func.slots[si];
                        let key = if func.is_slot_retired(crate::ir::SlotId(si as u32)) {
                            (0u32, 0u32, false)
                        } else {
                            ((s.size.max(8) + 7) & !7, s.align.max(8), s.is_indirect_ret)
                        };
                        slot_map[si] = live_slots.len() as u32;
                        live_slots.push(key);
                    }
                }
                id_map[v.index()] = next_id;
                next_id += 1;
                bl.push(v);
                total_live += 1;
            }
            live_insts.push(bl);
        }
        if total_live < 10 {
            return None;
        }
        Some(Self {
            func,
            rpo,
            block_map,
            live_insts,
            id_map,
            slot_map,
            live_slots,
            abi_arg_regs,
            total_live,
        })
    }

    fn hole_val(&self, v: crate::ir::ValueId) -> Option<HoleValue> {
        let rec = self.func.inst(v);
        let ty = self.func.ty(v);
        // L7 + Stage 2b: Float and SIMD vector constants live in Bank 1 (XMM/YMM/ZMM), not GPR holes.
        if matches!(self.func.types.shape(ty), TypeShape::Float { .. })
            || self.func.vec_width_bits(ty).is_some()
        {
            return None;
        }
        match rec.op {
            Opcode::Const => match &self.func.consts[rec.aux as usize] {
                crate::ir::ConstData::Scalar(c) => Some(HoleValue::Scalar(*c)),
                crate::ir::ConstData::SymbolAddress { symbol, addend } => Some(HoleValue::SymAddr(
                    self.func.symbols[symbol.index()].clone(),
                    *addend,
                )),
                crate::ir::ConstData::ZeroSized | crate::ir::ConstData::VecZero => None,
            },
            Opcode::SymbolAddr => Some(HoleValue::SymAddr(
                self.func.symbols[rec.aux as usize].clone(),
                0,
            )),
            _ => None,
        }
    }

    fn word_class(&self, ty: TyId) -> u8 {
        if let Some(bits) = self.func.vec_width_bits(ty) {
            return match bits {
                128 => 3,
                256 => 4,
                512 => 5,
                _ => 8,
            };
        }
        // L7: Distinguish Float32/Float64 from 1-word integers!
        match self.func.types.shape(ty) {
            TypeShape::Float { bits: 32 } => return 6,
            TypeShape::Float { bits: 64 } => return 7,
            _ => {}
        }
        match self.func.types.size_align(ty).map(|sa| sa.size) {
            Some(0) => 0,
            Some(1..=8) => 1,
            Some(9..=16) => 2,
            Some(_) => 8,
            None => 9,
        }
    }

    /// Exact machine-semantic type signature for instruction `v`: captures EVERY type bit that
    /// `isel.rs` inspects (`Load`/`Store` byte width, `is_32` ALU/Cmp/Unary/CMov flags,
    /// `IntToInt` truncation mask, 2-word `Pair` width), while allowing structurally identical
    /// monomorphizations over different nominal scalar types (e.g. `i8`/`i16`/`i32`/`isize`
    /// `ParseHex` or `u8`/`u16`/`u32` helpers) to merge safely!
    fn inst_type_sig(&self, v: crate::ir::ValueId) -> (u8, u32, u32) {
        let f = self.func;
        let rec = f.inst(v);
        let ty = f.ty(v);
        let wc = self.word_class(ty);
        let is_32_val = |t: TyId| -> u32 {
            match f.scalar_int_info(t) {
                Some((32, _)) => 1,
                Some((bits, false)) if bits <= 32 => 1,
                _ => 0,
            }
        };
        match rec.op {
            Opcode::Load => {
                let w = mem_access_bytes(f, ty);
                let sext_flag =
                    u32::from(f.scalar_int_info(ty).is_some_and(|(b, s)| s && b < 64));
                (wc, w, sext_flag)
            }
            Opcode::Store => {
                let vty = f.ty(crate::ir::ValueId(rec.b));
                let w = mem_access_bytes(f, vty);
                (wc, w, 0)
            }
            Opcode::BinOp => {
                let op = crate::ir::decode_binop(rec.aux);
                let is_cmp = matches!(
                    op,
                    kfrc_body::BinaryOp::Eq
                        | kfrc_body::BinaryOp::Ne
                        | kfrc_body::BinaryOp::Lt
                        | kfrc_body::BinaryOp::Le
                        | kfrc_body::BinaryOp::Gt
                        | kfrc_body::BinaryOp::Ge
                        | kfrc_body::BinaryOp::Cmp
                );
                let lhs_ty = f.ty(crate::ir::ValueId(rec.a));
                let (flag, width_tag) = if is_cmp {
                    let f32_or_narrow = match f.scalar_int_info(lhs_ty) {
                        Some((32, _)) => 1,
                        Some((bits, false)) if bits <= 32 && !rec.is_signed() => 1,
                        _ => 0,
                    };
                    let wt = match f.types.shape(lhs_ty) {
                        TypeShape::Float { bits } => 1000 + u32::from(*bits),
                        _ => f
                            .scalar_int_info(lhs_ty)
                            .map_or(0, |(b, s)| (u32::from(b) << 1) | u32::from(s)),
                    };
                    (f32_or_narrow, wt)
                } else {
                    let f32_flag = match f.scalar_int_info(ty) {
                        Some((32, _)) => 1,
                        Some((bits, false)) if bits <= 32 => {
                            u32::from(op != kfrc_body::BinaryOp::Shr || !rec.is_signed())
                        }
                        _ => 0,
                    };
                    let wt = match f.types.shape(ty) {
                        TypeShape::Float { bits } => 1000 + u32::from(*bits),
                        _ => f
                            .scalar_int_info(ty)
                            .map_or(0, |(b, s)| (u32::from(b) << 1) | u32::from(s)),
                    };
                    (f32_flag, wt)
                };
                (wc, flag, width_tag)
            }
            Opcode::UnaryOp => {
                let wt = match f.types.shape(ty) {
                    TypeShape::Bool => 1,
                    TypeShape::Float { bits } => 1000 + u32::from(*bits),
                    _ => f
                        .scalar_int_info(ty)
                        .map_or(0, |(b, s)| (u32::from(b) << 1) | u32::from(s)),
                };
                (wc, is_32_val(ty), wt)
            }
            Opcode::Select => {
                let c_ty = f.ty(crate::ir::ValueId(rec.aux));
                let c32 = match f.scalar_int_info(c_ty) {
                    Some((32, _)) => 1,
                    Some((bits, false)) if bits <= 32 => 1,
                    _ => 0,
                };
                (wc, is_32_val(ty), c32)
            }
            // Checked arithmetic takes its width and signedness from the
            // input, not the pair result. Intrinsics do the same; a float
            // conversion additionally depends on its result type.
            Opcode::CheckedBinOp => {
                let lhs = f.ty(crate::ir::ValueId(rec.a));
                (wc, super::machine_type_tag(f, lhs), 0)
            }
            Opcode::IntIntrinsic | Opcode::FloatIntrinsic => {
                let arg = f.extra_slice(rec.a, rec.b).first()
                    .map_or(ty, |&raw| f.ty(crate::ir::ValueId(raw)));
                (wc, super::machine_type_tag(f, arg), super::machine_type_tag(f, ty))
            }
            Opcode::Cast => {
                // L7: Distinguish CastKind, source/dest signedness, width, and float family so
                // e.g. `f64 -> i64` and `f64 -> u64` are NEVER merged into one helper!
                let src_ty = f.ty(crate::ir::ValueId(rec.a));
                let src_sig = super::machine_type_tag(f, src_ty);
                let dst_sig = super::machine_type_tag(f, ty);
                let sig_a = ((rec.aux & 0xFF) << 16) | (src_sig & 0xFFFF);
                (wc, sig_a, dst_sig)
            }
            Opcode::VecUnary | Opcode::VecBinOp => {
                let src_w = f
                    .vec_width_bits(f.ty(crate::ir::ValueId(rec.a)))
                    .map_or(0, u32::from);
                (wc, src_w, rec.aux)
            }
            Opcode::VecOp3 => {
                let src_w = f
                    .extra_slice(rec.a, rec.b)
                    .first()
                    .and_then(|&id| f.vec_width_bits(f.ty(crate::ir::ValueId(id))))
                    .map_or(0, u32::from);
                (wc, src_w, rec.aux)
            }
            Opcode::Call | Opcode::CallIndirect => {
                let is_pair = f
                    .types
                    .size_align(ty)
                    .is_some_and(|sa| sa.size > 8 && sa.size <= 16)
                    && f.vec_width_bits(ty).is_none();
                (wc, u32::from(is_pair), f.vec_width_bits(ty).map_or(0, u32::from))
            }
            _ => (wc, 0, 0),
        }
    }

    fn skeleton_hash(&self) -> u64 {
        let f = self.func;
        let mut h = FxHasher::default();
        f.calling_conv.hash(&mut h);
        f.abi.args.hash(&mut h);
        f.abi.ret.hash(&mut h);
        f.target_features.hash(&mut h);
        self.word_class(f.return_ty).hash(&mut h);
        f.param_tys.len().hash(&mut h);
        for &pt in &f.param_tys {
            self.word_class(pt).hash(&mut h);
        }
        self.live_slots.hash(&mut h);
        self.rpo.len().hash(&mut h);
        for (ri, &bb) in self.rpo.iter().enumerate() {
            let blk = &f.blocks[bb.index()];
            (blk.params.len(), blk.is_cold, blk.loop_depth).hash(&mut h);
            for &bp in &blk.params {
                self.word_class(f.ty(bp)).hash(&mut h);
            }
            self.live_insts[ri].len().hash(&mut h);
            for &v in &self.live_insts[ri] {
                let rec = f.inst(v);
                // Unify `Opcode::Const(SymbolAddress)` and `Opcode::SymbolAddr` so functions
                // differing only in `core::panic::Location` or constant symbol pointers hash
                // into the same merge bucket.
                let is_sym_hole = matches!(
                    rec.op,
                    Opcode::SymbolAddr
                ) || (rec.op == Opcode::Const
                    && matches!(
                        f.consts.get(rec.aux as usize),
                        Some(crate::ir::ConstData::SymbolAddress { .. })
                    ));
                if is_sym_hole {
                    (Opcode::SymbolAddr as u8, rec.flags).hash(&mut h);
                } else {
                    (rec.op as u8, rec.flags).hash(&mut h);
                }
                self.inst_type_sig(v).hash(&mut h);
                match rec.op {
                    Opcode::Const => {
                        let tag: u8 = match &f.consts[rec.aux as usize] {
                            crate::ir::ConstData::Scalar(_) => 1,
                            crate::ir::ConstData::SymbolAddress { .. } => 2,
                            crate::ir::ConstData::ZeroSized => 3,
                            crate::ir::ConstData::VecZero => 4,
                        };
                        tag.hash(&mut h);
                    }
                    Opcode::SymbolAddr => {
                        2u8.hash(&mut h);
                    }
                    Opcode::SlotAddr => {
                        let cs = self.slot_map.get(rec.aux as usize).copied().unwrap_or(u32::MAX);
                        cs.hash(&mut h);
                    }
                    Opcode::TlsAddr => {
                        f.symbols[rec.aux as usize].hash(&mut h);
                    }
                    Opcode::Call => {
                        let c = &f.callees[rec.aux as usize];
                        c.symbol.hash(&mut h);
                        c.calling_conv.hash(&mut h);
                        c.atomic_kind.hash(&mut h);
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    Opcode::CallIndirect => {
                        if let Some(abi) = f.indirect_abis.get(rec.aux as usize) {
                            abi.hash(&mut h);
                        } else {
                            rec.aux.hash(&mut h);
                        }
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    Opcode::InlineAsm => {
                        if let Some(asm) = f.inline_asms.get(rec.aux as usize) {
                            asm.hash(&mut h);
                        } else {
                            rec.aux.hash(&mut h);
                        }
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    Opcode::IntIntrinsic => {
                        if let Some(intr) = f.intrinsics.get(rec.aux as usize) {
                            intr.hash(&mut h);
                        } else {
                            rec.aux.hash(&mut h);
                        }
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    op if op.uses_extra_slice() => {
                        rec.aux.hash(&mut h);
                        for &raw in f.extra_slice(rec.a, rec.b) {
                            self.id_map[raw as usize].hash(&mut h);
                        }
                    }
                    Opcode::Select => {
                        self.id_map[rec.aux as usize].hash(&mut h);
                        self.id_map[rec.a as usize].hash(&mut h);
                        self.id_map[rec.b as usize].hash(&mut h);
                    }
                    Opcode::BinOp
                    | Opcode::CheckedBinOp
                    | Opcode::MakeSlice
                    | Opcode::PackWords
                    | Opcode::IndexAddr
                    | Opcode::Store
                    | Opcode::BoundsCheck
                    | Opcode::VecBinOp => {
                        rec.aux.hash(&mut h);
                        self.id_map[rec.a as usize].hash(&mut h);
                        self.id_map[rec.b as usize].hash(&mut h);
                    }
                    Opcode::HeapAlloc => {
                        let decl = f.heap_alloc_decl(rec.aux);
                        let sym = decl.alloc_sym.and_then(|s| f.symbols.get(s as usize));
                        (
                            decl.kind,
                            decl.zeroed,
                            decl.elem_needs_drop,
                            decl.elidable_std_alloc,
                            sym,
                        )
                            .hash(&mut h);
                        self.id_map[rec.a as usize].hash(&mut h);
                        self.id_map[rec.b as usize].hash(&mut h);
                    }
                    Opcode::Copy
                    | Opcode::Opaque
                    | Opcode::Cast
                    | Opcode::UnaryOp
                    | Opcode::FieldAddr
                    | Opcode::Load
                    | Opcode::ExtractWord
                    | Opcode::Assume
                    | Opcode::Escape
                    | Opcode::VecUnary => {
                        rec.aux.hash(&mut h);
                        self.id_map[rec.a as usize].hash(&mut h);
                    }
                    _ => {
                        rec.aux.hash(&mut h);
                        rec.a.hash(&mut h);
                        rec.b.hash(&mut h);
                    }
                }
            }
            match &blk.term {
                Terminator::Goto(t) => {
                    0u8.hash(&mut h);
                    self.block_map[t.block.index()].hash(&mut h);
                    for &a in f.edge_arg_slice(t.args) {
                        self.id_map[a.index()].hash(&mut h);
                    }
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    1u8.hash(&mut h);
                    self.id_map[cond.index()].hash(&mut h);
                    self.block_map[then_target.block.index()].hash(&mut h);
                    for &a in f.edge_arg_slice(then_target.args) {
                        self.id_map[a.index()].hash(&mut h);
                    }
                    self.block_map[else_target.block.index()].hash(&mut h);
                    for &a in f.edge_arg_slice(else_target.args) {
                        self.id_map[a.index()].hash(&mut h);
                    }
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    2u8.hash(&mut h);
                    self.id_map[discriminant.index()].hash(&mut h);
                    cases.len().hash(&mut h);
                    for &(k, t) in cases {
                        (k, self.block_map[t.block.index()]).hash(&mut h);
                        for &a in f.edge_arg_slice(t.args) {
                            self.id_map[a.index()].hash(&mut h);
                        }
                    }
                    self.block_map[otherwise.block.index()].hash(&mut h);
                    for &a in f.edge_arg_slice(otherwise.args) {
                        self.id_map[a.index()].hash(&mut h);
                    }
                }
                Terminator::Return(rv) => {
                    3u8.hash(&mut h);
                    rv.map(|v| self.id_map[v.index()]).hash(&mut h);
                }
                Terminator::Trap { reason } => {
                    4u8.hash(&mut h);
                    reason.hash(&mut h);
                }
                Terminator::Unreachable => {
                    5u8.hash(&mut h);
                }
            }
        }
        h.finish()
    }
}

fn exact_skeleton_diffs(a: &CanonView<'_>, b: &CanonView<'_>) -> Option<Vec<(usize, usize)>> {
    let (fa, fb) = (a.func, b.func);
    if fa.calling_conv != fb.calling_conv
        || fa.is_nounwind != fb.is_nounwind
        || fa.abi.args != fb.abi.args
        || fa.abi.ret != fb.abi.ret
        || fa.target_features != fb.target_features
        || a.word_class(fa.return_ty) != b.word_class(fb.return_ty)
        || fa.param_tys.len() != fb.param_tys.len()
        || a.live_slots != b.live_slots
        || a.rpo.len() != b.rpo.len()
    {
        return None;
    }
    for (&pa, &pb) in fa.param_tys.iter().zip(fb.param_tys.iter()) {
        if a.word_class(pa) != b.word_class(pb) {
            return None;
        }
    }
    let mut diffs: Vec<(usize, usize)> = Vec::new();
    for ri in 0..a.rpo.len() {
        let (ba, bb) = (&fa.blocks[a.rpo[ri].index()], &fb.blocks[b.rpo[ri].index()]);
        if ba.params.len() != bb.params.len()
            || ba.is_cold != bb.is_cold
            || ba.loop_depth != bb.loop_depth
            || a.live_insts[ri].len() != b.live_insts[ri].len()
        {
            return None;
        }
        for (&bpa, &bpb) in ba.params.iter().zip(bb.params.iter()) {
            if a.word_class(fa.ty(bpa)) != b.word_class(fb.ty(bpb)) {
                return None;
            }
        }
        for ii in 0..a.live_insts[ri].len() {
            let va = a.live_insts[ri][ii];
            let vb = b.live_insts[ri][ii];
            let ra = fa.inst(va);
            let rb = fb.inst(vb);
            let ops_compatible = ra.op == rb.op
                || matches!(
                    (ra.op, rb.op),
                    (Opcode::Const, Opcode::SymbolAddr) | (Opcode::SymbolAddr, Opcode::Const)
                );
            if !ops_compatible || ra.flags != rb.flags || a.inst_type_sig(va) != b.inst_type_sig(vb)
            {
                return None;
            }
            match ra.op {
                Opcode::Const | Opcode::SymbolAddr => {
                    let ha = a.hole_val(va);
                    let hb = b.hole_val(vb);
                    if ha.is_none() && hb.is_none() {
                        if ra.op != rb.op {
                            return None;
                        }
                        // Non-hole constants (e.g., Float/VecZero/ZeroSized): must match identically.
                        let same = match ra.op {
                            Opcode::Const => {
                                match (&fa.consts[ra.aux as usize], &fb.consts[rb.aux as usize]) {
                                    (
                                        crate::ir::ConstData::Scalar(x),
                                        crate::ir::ConstData::Scalar(y),
                                    ) => x == y,
                                    (
                                        crate::ir::ConstData::ZeroSized,
                                        crate::ir::ConstData::ZeroSized,
                                    )
                                    | (
                                        crate::ir::ConstData::VecZero,
                                        crate::ir::ConstData::VecZero,
                                    ) => true,
                                    (
                                        crate::ir::ConstData::SymbolAddress {
                                            symbol: sa,
                                            addend: aa,
                                        },
                                        crate::ir::ConstData::SymbolAddress {
                                            symbol: sb,
                                            addend: ab,
                                        },
                                    ) => {
                                        aa == ab
                                            && fa.symbols[sa.index()] == fb.symbols[sb.index()]
                                    }
                                    _ => false,
                                }
                            }
                            Opcode::SymbolAddr => {
                                fa.symbols[ra.aux as usize] == fb.symbols[rb.aux as usize]
                            }
                            _ => false,
                        };
                        if !same {
                            return None;
                        }
                    } else if ha != hb {
                        let (Some(hv_a), Some(hv_b)) = (ha, hb) else {
                            return None;
                        };
                        if std::mem::discriminant(&hv_a) != std::mem::discriminant(&hv_b) {
                            return None;
                        }
                        // Ensure hole value fits in 1 register (`<= 8` bytes, non-ZST).
                        if !fa
                            .types
                            .size_align(fa.ty(va))
                            .is_some_and(|sa| sa.size >= 1 && sa.size <= 8)
                        {
                            return None;
                        }
                        diffs.push((ri, ii));
                    }
                }
                Opcode::TlsAddr => {
                    if fa.symbols[ra.aux as usize] != fb.symbols[rb.aux as usize] {
                        return None;
                    }
                }
                Opcode::Call => {
                    let ca = &fa.callees[ra.aux as usize];
                    let cb = &fb.callees[rb.aux as usize];
                    if ca.symbol != cb.symbol
                        || ca.calling_conv != cb.calling_conv
                        || ca.atomic_kind != cb.atomic_kind
                    {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                Opcode::CallIndirect => {
                    if fa.indirect_abis.get(ra.aux as usize)
                        != fb.indirect_abis.get(rb.aux as usize)
                    {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                Opcode::InlineAsm => {
                    if fa.inline_asms.get(ra.aux as usize) != fb.inline_asms.get(rb.aux as usize) {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                Opcode::IntIntrinsic => {
                    if fa.intrinsics.get(ra.aux as usize) != fb.intrinsics.get(rb.aux as usize) {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                op if op.uses_extra_slice() => {
                    if ra.aux != rb.aux {
                        return None;
                    }
                    let ea = fa.extra_slice(ra.a, ra.b);
                    let eb = fb.extra_slice(rb.a, rb.b);
                    if ea.len() != eb.len()
                        || ea.iter().zip(eb.iter()).any(|(&x, &y)| a.id_map[x as usize] != b.id_map[y as usize])
                    {
                        return None;
                    }
                }
                Opcode::Select => {
                    if a.id_map[ra.aux as usize] != b.id_map[rb.aux as usize]
                        || a.id_map[ra.a as usize] != b.id_map[rb.a as usize]
                        || a.id_map[ra.b as usize] != b.id_map[rb.b as usize]
                    {
                        return None;
                    }
                }
                Opcode::BinOp
                | Opcode::CheckedBinOp
                | Opcode::MakeSlice
                | Opcode::PackWords
                | Opcode::IndexAddr
                | Opcode::Store
                | Opcode::BoundsCheck
                | Opcode::VecBinOp => {
                    if ra.aux != rb.aux
                        || a.id_map[ra.a as usize] != b.id_map[rb.a as usize]
                        || a.id_map[ra.b as usize] != b.id_map[rb.b as usize]
                    {
                        return None;
                    }
                }
                Opcode::HeapAlloc => {
                    let da = fa.heap_alloc_decl(ra.aux);
                    let db = fb.heap_alloc_decl(rb.aux);
                    let sa = da.alloc_sym.and_then(|s| fa.symbols.get(s as usize));
                    let sb = db.alloc_sym.and_then(|s| fb.symbols.get(s as usize));
                    if da.kind != db.kind
                        || da.zeroed != db.zeroed
                        || da.elem_needs_drop != db.elem_needs_drop
                        || da.elidable_std_alloc != db.elidable_std_alloc
                        || sa != sb
                        || a.id_map[ra.a as usize] != b.id_map[rb.a as usize]
                        || a.id_map[ra.b as usize] != b.id_map[rb.b as usize]
                    {
                        return None;
                    }
                }
                Opcode::Copy
                | Opcode::Opaque
                | Opcode::Cast
                | Opcode::UnaryOp
                | Opcode::FieldAddr
                | Opcode::Load
                | Opcode::ExtractWord
                | Opcode::Assume
                | Opcode::Escape
                | Opcode::VecUnary => {
                    if ra.aux != rb.aux || a.id_map[ra.a as usize] != b.id_map[rb.a as usize] {
                        return None;
                    }
                }
                Opcode::SlotAddr => {
                    let sa = a.slot_map.get(ra.aux as usize).copied().unwrap_or(u32::MAX);
                    let sb = b.slot_map.get(rb.aux as usize).copied().unwrap_or(u32::MAX);
                    if sa != sb {
                        return None;
                    }
                }
                _ => {
                    if (ra.aux, ra.a, ra.b) != (rb.aux, rb.a, rb.b) {
                        return None;
                    }
                }
            }
        }
        let target_eq = |ta: crate::ir::JumpTarget, tb: crate::ir::JumpTarget| -> bool {
            if a.block_map[ta.block.index()] != b.block_map[tb.block.index()] {
                return false;
            }
            let aa = fa.edge_arg_slice(ta.args);
            let ab = fb.edge_arg_slice(tb.args);
            aa.len() == ab.len()
                && aa.iter().zip(ab.iter()).all(|(&x, &y)| a.id_map[x.index()] == b.id_map[y.index()])
        };
        let term_ok = match (&ba.term, &bb.term) {
            (Terminator::Goto(ta), Terminator::Goto(tb)) => target_eq(*ta, *tb),
            (
                Terminator::Branch {
                    cond: ca,
                    then_target: ta1,
                    else_target: ea1,
                },
                Terminator::Branch {
                    cond: cb,
                    then_target: tb1,
                    else_target: eb1,
                },
            ) => a.id_map[ca.index()] == b.id_map[cb.index()] && target_eq(*ta1, *tb1) && target_eq(*ea1, *eb1),
            (
                Terminator::Switch {
                    discriminant: da,
                    cases: ca,
                    otherwise: oa,
                },
                Terminator::Switch {
                    discriminant: db,
                    cases: cb,
                    otherwise: ob,
                },
            ) => {
                a.id_map[da.index()] == b.id_map[db.index()]
                    && ca.len() == cb.len()
                    && target_eq(*oa, *ob)
                    && ca.iter().zip(cb.iter()).all(|(&(ka, ta), &(kb, tb))| ka == kb && target_eq(ta, tb))
            }
            (Terminator::Return(ra), Terminator::Return(rb)) => {
                ra.map(|v| a.id_map[v.index()]) == rb.map(|v| b.id_map[v.index()])
            }
            (Terminator::Trap { reason: ra }, Terminator::Trap { reason: rb }) => ra == rb,
            (Terminator::Unreachable, Terminator::Unreachable) => true,
            _ => false,
        };
        if !term_ok {
            return None;
        }
    }
    Some(diffs)
}

/// Parameterized Safe Function Merging (Shape Polymorphism / MergeFunctions, Issue #24 P1.2):
/// Finds groups of `>= 2` live L-IR functions with 100% identical CFG, opcodes, slots, ABI,
/// and type layouts that differ ONLY in `1..=4` scalar or symbol-address constants (such as
/// Unicode table lookups `word_category`/`sentence_category`/`grapheme_category`/`emoji_category`
/// or `XID_Start`/`XID_Continue`), outlines ONE shared internal helper taking those constants
/// as extra SysV register parameters, and rewrites each original function into a 1-block
/// sibling tail-call wrapper (`lea/mov; jmp __kfrc_merged_...`)!
pub fn merge_parameterized_functions<F: std::borrow::Borrow<Function>>(
    funcs: &HashMap<String, F>,
    live_order: &[String],
) -> Vec<MergedGroup> {
    let mut views: HashMap<String, (CanonView<'_>, u64)> = HashMap::default();
    let mut buckets: HashMap<u64, Vec<String>> = HashMap::default();
    for sym in live_order {
        if let Some(f) = funcs.get(sym)
            && let Some(view) = CanonView::build(f.borrow())
        {
            let h = view.skeleton_hash();
            buckets.entry(h).or_default().push(sym.clone());
            views.insert(sym.clone(), (view, h));
        }
    }

    let mut groups = Vec::new();
    let mut group_id = 0usize;
    let mut claimed: kfrc_body::fx_hash::HashSet<String> = kfrc_body::fx_hash::HashSet::default();

    'canonical: for sym in live_order {
        if claimed.contains(sym) {
            continue;
        }
        let Some((canon_view, h)) = views.get(sym) else {
            continue;
        };
        let Some(bucket) = buckets.get(h) else {
            continue;
        };
        if bucket.len() < 2 {
            continue;
        }
        let reg_holes_cap = 6usize.saturating_sub(canon_view.abi_arg_regs);
        // Wave 1A: Never degrade hot-loop engines (e.g. `regex_automata::meta::regex::Regex::search`)
        // via parameterized `.rodata` descriptor merging or hot-path function-pointer holes!
        // Exact 0-diff cross-CGU duplicates (`diffs.is_empty()`) are STILL merged cleanly.
        let canon_fn: &Function = funcs[sym].borrow();
        let is_cold_tier = canon_fn.compile_tier == crate::ir::CompileTier::Tier0Cold;
        let direct_cap = if is_cold_tier {
            reg_holes_cap.min(2)
        } else {
            reg_holes_cap
        };
        let min_live = |holes: usize| match (is_cold_tier, holes > direct_cap) {
            (true, false) => 12 + holes,
            (true, true) => 18 + holes,
            (false, false) => 22 + holes * 3,
            (false, true) => 40 + holes * 2,
        };
        let has_hot_loop = canon_fn
            .blocks
            .iter()
            .any(|b| b.loop_depth > 0 && !b.is_cold);
        let forbid_param_merge = has_hot_loop && canon_view.total_live >= 80;
        // Backend v3 M1 (`tiered-pipeline.md` §3.3):
        // - Up to `reg_holes_cap` holes (<= 2 for cold tier) pass directly in SysV arg regs.
        // - Larger hole sets (> 2 on cold tier, > reg_holes_cap, or when ABI arg regs are full
        //   on cold functions with >= 40 live insts) pack into one 8B-aligned read-only `.rodata`
        //   descriptor passed as a single extra pointer parameter.
        // - Exact 0-diff duplicates (`diffs.is_empty()`) ALWAYS merge regardless of `abi_arg_regs`.
        let max_holes = if forbid_param_merge {
            0usize
        } else if reg_holes_cap == 0 {
            if is_cold_tier && canon_view.total_live >= 40 {
                16usize
            } else {
                0usize
            }
        } else if is_cold_tier {
            24usize
        } else if canon_view.total_live >= 30 {
            16usize
        } else {
            reg_holes_cap
        };

        // Precompute any `SymbolAddr` values used directly as `CallIndirect` function pointers
        // in non-cold blocks so we never turn hot direct/known calls into indirect `.rodata` loads.
        let mut hot_call_sym_vals: kfrc_body::fx_hash::HashSet<crate::ir::ValueId> =
            Default::default();
        if max_holes > 0 {
            for b in &canon_fn.blocks {
                if b.is_cold {
                    continue;
                }
                for &v in &b.insts {
                    let rec = canon_fn.inst(v);
                    if !rec.is_dead() && rec.op == Opcode::CallIndirect {
                        if let Some(&fn_raw) = canon_fn.extra_slice(rec.a, rec.b).first() {
                            hot_call_sym_vals.insert(crate::ir::ValueId(fn_raw));
                        }
                    }
                }
            }
        }

        // Collect all unclaimed members in this bucket whose diff union fits in `<= max_holes`!
        let mut members: Vec<String> = vec![sym.clone()];
        let mut union_diffs: Vec<(usize, usize)> = Vec::new();

        for cand in bucket {
            if cand == sym || claimed.contains(cand) {
                continue;
            }
            let Some((cand_view, _)) = views.get(cand) else {
                continue;
            };
            let Some(diffs) = exact_skeleton_diffs(canon_view, cand_view) else {
                continue;
            };
            if diffs.is_empty() {
                // Exact 0-diff cross-CGU duplicate (including address-taken vtable functions!):
                // joins this group with zero extra holes!
                members.push(cand.clone());
                continue;
            }
            if max_holes == 0 {
                continue;
            }
            // Reject parameterized merging if any diff sits inside a hot loop or turns a hot
            // callee pointer into a descriptor hole (non-loop generic monomorphizations like
            // `grep_searcher` / `grep_printer` still merge cleanly for `.text` density!).
            let diff_hurts_hot_path = diffs.iter().any(|&(ri, ii)| {
                let bb = canon_view.rpo[ri];
                let blk = &canon_fn.blocks[bb.index()];
                let v = canon_view.live_insts[ri][ii];
                (!blk.is_cold && blk.loop_depth > 0) || hot_call_sym_vals.contains(&v)
            });
            if diff_hurts_hot_path {
                continue;
            }
            let mut trial_union = union_diffs.clone();
            for pos in diffs {
                if !trial_union.contains(&pos) {
                    trial_union.push(pos);
                }
            }
            // Deduplicate positions that carry identical hole values across ALL current members!
            let mut logical_count = 0usize;
            let mut seen_tuples: Vec<Vec<HoleValue>> = Vec::new();
            let mut all_valid = true;
            for &(bi, ii) in &trial_union {
                let mut tuple = Vec::with_capacity(members.len() + 1);
                for m in &members {
                    let mv = &views[m].0;
                    let Some(hv) = mv.hole_val(mv.live_insts[bi][ii]) else {
                        all_valid = false;
                        break;
                    };
                    tuple.push(hv);
                }
                if !all_valid {
                    break;
                }
                let Some(hv) = cand_view.hole_val(cand_view.live_insts[bi][ii]) else {
                    all_valid = false;
                    break;
                };
                tuple.push(hv);
                if !seen_tuples.contains(&tuple) {
                    seen_tuples.push(tuple);
                    logical_count += 1;
                }
            }
            if all_valid && logical_count >= 1 && logical_count <= max_holes {
                // Appending a member can split equal columns but never coalesce
                // distinct ones. The cost is monotone even at the descriptor
                // boundary. Abandon this entire group, not just this candidate:
                // keeping the prefix would change the greedy merge decision.
                if canon_view.total_live < min_live(logical_count) {
                    continue 'canonical;
                }
                union_diffs = trial_union;
                members.push(cand.clone());
            }
        }

        if members.len() < 2 {
            continue;
        }

        // Map each `(bi, ii)` in `union_diffs` to its deduplicated logical hole index `0..H`.
        let mut seen_tuples: Vec<Vec<HoleValue>> = Vec::new();
        let mut pos_to_hole: Vec<(usize, usize, usize)> = Vec::new();
        let mut hole_rep_pos: Vec<(usize, usize)> = Vec::new();
        for &(bi, ii) in &union_diffs {
            let tuple: Vec<HoleValue> = members
                .iter()
                .map(|m| {
                    let mv = &views[m].0;
                    mv.hole_val(mv.live_insts[bi][ii]).unwrap()
                })
                .collect();
            let hidx = if let Some(p) = seen_tuples.iter().position(|t| t == &tuple) {
                p
            } else {
                let p = seen_tuples.len();
                seen_tuples.push(tuple);
                hole_rep_pos.push((bi, ii));
                p
            };
            pos_to_hole.push((bi, ii, hidx));
        }
        let num_holes = hole_rep_pos.len();
        if num_holes > max_holes {
            continue;
        }

        // CanonView::build already checks the minimum size for exact duplicates.
        let use_desc_table = num_holes > direct_cap;

        for m in &members {
            claimed.insert(m.clone());
        }

        // Build shared internal helper from `canon`!
        let mut name_hasher = FxHasher::default();
        sym.hash(&mut name_hasher);
        let helper_sym = format!("__kfrc_merged_{:016x}_{group_id}", name_hasher.finish());
        group_id += 1;

        let mut helper = canon_view.func.clone();
        helper.symbol = helper_sym.clone();
        helper.calling_conv = canon_fn.calling_conv;
        helper.compile_tier = canon_fn.compile_tier;
        helper.is_nounwind = canon_fn.is_nounwind;
        // Clear all constant/range facts so `canon`-specific facts never leak into other members!
        for fact in helper.facts_mut() {
            *fact = ValueFact::Unknown;
        }
        if use_desc_table {
            // Append ONE descriptor-pointer parameter (`*const u64`) and replace each hole
            // instruction with `Load(desc_param, offset = hidx * 8)`!
            let u64_ty = helper.types.intern_shape(TypeShape::Int {
                width: kfrc_body::IntegerWidth::W64,
                signed: false,
            });
            let ptr_ty = helper.types.intern_shape(TypeShape::RawPointer {
                pointee: u64_ty,
                mutability: kfrc_body::Mutability::Not,
            });
            let desc_param = helper.add_param(ptr_ty, ValueFact::NonNull, (num_holes * 8) as u32);
            helper.abi.args.push(PassMode::Direct);
            for &(bi, ii, hidx) in &pos_to_hole {
                let inst_v = canon_view.live_insts[bi][ii];
                *helper.inst_mut(inst_v) = crate::ir::InstRec::new(
                    Opcode::Load,
                    crate::alias::AliasDomain::NONE,
                    (hidx * 8) as u32,
                    desc_param.0,
                    0,
                );
            }
        } else {
            let mut hole_params = Vec::with_capacity(num_holes);
            for &(bi, ii) in &hole_rep_pos {
                let hole_ty = helper.ty(canon_view.live_insts[bi][ii]);
                let pv = helper.add_param(hole_ty, ValueFact::Unknown, 0);
                helper.abi.args.push(PassMode::Direct);
                hole_params.push(pv);
            }
            for &(bi, ii, hidx) in &pos_to_hole {
                let inst_v = canon_view.live_insts[bi][ii];
                *helper.inst_mut(inst_v) = crate::ir::InstRec::new(
                    Opcode::Copy,
                    crate::alias::AliasDomain::NONE,
                    0,
                    hole_params[hidx].0,
                    0,
                );
            }
        }
        helper.analyze_cfg_and_uses();

        // Build 1-block sibling tail-call wrapper for every member (including `canon`)!
        let mut wrappers = Vec::with_capacity(members.len());
        for (mi, m_sym) in members.iter().enumerate() {
            let orig = views[m_sym].0.func;
            let mut w = Function::new(
                orig.symbol.clone(),
                orig.abi.clone(),
                orig.return_ty,
                orig.types.clone(),
            );
            w.calling_conv = orig.calling_conv;
            w.compile_tier = orig.compile_tier;
            w.is_nounwind = orig.is_nounwind;
            w.data_objects = orig.data_objects.clone();
            w.target_features = orig.target_features.clone();

            let mut call_args: Vec<u32> = Vec::with_capacity(orig.param_values.len() + num_holes);
            for (pi, &pty) in orig.param_tys.iter().enumerate() {
                let pv = w.alloc_inst(
                    crate::ir::InstRec::new(
                        Opcode::Param,
                        crate::alias::AliasDomain::NONE,
                        pi as u32,
                        0,
                        0,
                    ),
                    pty,
                    ValueFact::Unknown,
                );
                w.param_values.push(pv);
                w.param_tys.push(pty);
                call_args.push(pv.0);
            }
            let entry = w.new_block();
            let desc_obj = if use_desc_table {
                let desc_sym = format!(".Lkfrc_mdesc_{helper_sym}_{mi}");
                let mut bytes = vec![0u8; num_holes * 8];
                let mut relocs = Vec::new();
                for hi in 0..num_holes {
                    let off = hi * 8;
                    match &seen_tuples[hi][mi] {
                        HoleValue::Scalar(c) => {
                            bytes[off..off + 8].copy_from_slice(&(*c as u64).to_le_bytes());
                        }
                        HoleValue::SymAddr(s, addend) => {
                            relocs.push(kfrc_body::DataRelocation {
                                offset: off as u64,
                                target: s.clone(),
                                addend: *addend,
                            });
                        }
                    }
                }
                let sid = w.intern_symbol(&desc_sym);
                let u64_ty = w.types.intern_shape(TypeShape::Int {
                    width: kfrc_body::IntegerWidth::W64,
                    signed: false,
                });
                let ptr_ty = w.types.intern_shape(TypeShape::RawPointer {
                    pointee: u64_ty,
                    mutability: kfrc_body::Mutability::Not,
                });
                let desc_v = w.append_inst(
                    entry,
                    crate::ir::InstRec::new(
                        Opcode::SymbolAddr,
                        crate::alias::AliasDomain::NONE,
                        sid.0,
                        0,
                        0,
                    ),
                    ptr_ty,
                    ValueFact::NonNull,
                );
                call_args.push(desc_v.0);
                Some(kfrc_body::DataObject {
                    symbol: desc_sym,
                    binding: kfrc_body::DataBinding::Local,
                    bytes: bytes.into(),
                    align: 8,
                    writable: false,
                    thread_local: false,
                    unnamed_address: true,
                    relocations: relocs,
                })
            } else {
                for (hi, &(bi, ii)) in hole_rep_pos.iter().enumerate() {
                    let hole_ty = orig.ty(views[m_sym].0.live_insts[bi][ii]);
                    let hv = &seen_tuples[hi][mi];
                    let arg_v = match hv {
                        HoleValue::Scalar(c) => {
                            let cid = w.add_const(crate::ir::ConstData::Scalar(*c));
                            w.append_inst(
                                entry,
                                crate::ir::InstRec::new(
                                    Opcode::Const,
                                    crate::alias::AliasDomain::NONE,
                                    cid.0,
                                    0,
                                    0,
                                ),
                                hole_ty,
                                ValueFact::from_scalar(*c),
                            )
                        }
                        HoleValue::SymAddr(s, addend) => {
                            let sid = w.intern_symbol(s);
                            if *addend == 0 {
                                w.append_inst(
                                    entry,
                                    crate::ir::InstRec::new(
                                        Opcode::SymbolAddr,
                                        crate::alias::AliasDomain::NONE,
                                        sid.0,
                                        0,
                                        0,
                                    ),
                                    hole_ty,
                                    ValueFact::NonNull,
                                )
                            } else {
                                let cid = w.add_const(crate::ir::ConstData::SymbolAddress {
                                    symbol: sid,
                                    addend: *addend,
                                });
                                w.append_inst(
                                    entry,
                                    crate::ir::InstRec::new(
                                        Opcode::Const,
                                        crate::alias::AliasDomain::NONE,
                                        cid.0,
                                        0,
                                        0,
                                    ),
                                    hole_ty,
                                    ValueFact::NonNull,
                                )
                            }
                        }
                    };
                    call_args.push(arg_v.0);
                }
                None
            };
            let callee_id = w.add_callee(crate::ir::CalleeDecl {
                symbol: helper_sym.clone(),
                abi: helper.abi.clone(),
                calling_conv: helper.calling_conv,
                atomic_kind: None,
            });
            let (args_start, args_len) = w.push_extra(&call_args);
            let call_v = w.append_inst(
                entry,
                crate::ir::InstRec::new(
                    Opcode::Call,
                    crate::alias::AliasDomain::NONE,
                    callee_id.0,
                    args_start,
                    args_len,
                ),
                orig.return_ty,
                ValueFact::Unknown,
            );
            let is_unit_ret = orig.abi.ret == PassMode::Ignore
                || matches!(
                    orig.types.shape(orig.return_ty),
                    TypeShape::Unit | TypeShape::Never
                );
            w.blocks[entry.index()].term = Terminator::Return(if is_unit_ret {
                None
            } else {
                Some(call_v)
            });
            w.analyze_cfg_and_uses();
            wrappers.push((m_sym.clone(), w, desc_obj));
        }

        groups.push(MergedGroup { helper, wrappers });
    }

    groups
}
