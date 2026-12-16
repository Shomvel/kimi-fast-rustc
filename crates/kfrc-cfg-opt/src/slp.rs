//! Intra-block Superword-Level Parallelism (`slp`) vectorizer.
//!
//! Adapted for `kfrc-cfg-ir` from `0xtlt/forge` (`forge-opt/src/slp.rs`, MIT OR Apache-2.0):
//!
//! Seeds from contiguous 16-byte runs of scalar stores in a single block (`16x u8`, `8x u16`,
//! `4x u32`, `2x u64`) sharing a base pointer and consecutive byte offsets `off + k*W`.
//! Grows isomorphic expression trees bottom-up into 128-bit `VecUnary`/`VecBinOp` operations:
//! - Consecutive loads -> single 16-byte `Opcode::Load` (`TypeShape::Simd`)
//! - Identical scalar across all lanes -> `VecUnary(Splat8/16/32/64)`
//! - All scalar constants -> packed 128-bit `ConstData::Scalar(u128)`
//! - Isomorphic integer `BinOp` (`Add`/`Sub`/`BitAnd`/`BitOr`/`BitXor`) -> `VecBinOp`
//!
//! Strict alias/memory-window safety and a profitability cost model ensure SLP only fires
//! when vectorization is 100% sound and strictly reduces instruction count.

pub(crate) mod lookup;
pub(crate) mod recurrence;

use kfrc_body::fx_hash::{HashMap, HashSet};

use kfrc_body::{BinaryOp, CastKind, IntegerWidth, Simd128Op, SizeAlign, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::{AliasDomain, EscapeState, may_alias};
use kfrc_cfg_ir::ir::{
    BlockId, CallingConv, ConstData, Function, InstRec, Opcode, ValueFact, ValueId, decode_binop,
    encode_simd128,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlpStats {
    pub store_packs_vectorized: u32,
}

const MAX_BLOCK_INSTS: usize = 512;
const MAX_TREE_DEPTH: u32 = 8;

use crate::util::const_scalar_of as scalar_const_u64;

/// Decompose a pointer value + static byte offset into `(root_base, byte_offset)`.
#[inline]
fn decompose_addr(func: &Function, ptr: ValueId, extra_off: u32) -> (ValueId, i64) {
    kfrc_cfg_ir::pointer::trace_base_offset_signed(func, ptr, extra_off)
}

fn map_binop_to_simd(bop: BinaryOp, elem_bytes: u32) -> Option<Simd128Op> {
    match (bop, elem_bytes) {
        (BinaryOp::Add | BinaryOp::AddUnchecked, 1) => Some(Simd128Op::Add8),
        (BinaryOp::Add | BinaryOp::AddUnchecked, 2) => Some(Simd128Op::Add16),
        (BinaryOp::Add | BinaryOp::AddUnchecked, 4) => Some(Simd128Op::Add32),
        (BinaryOp::Add | BinaryOp::AddUnchecked, 8) => Some(Simd128Op::Add64),
        (BinaryOp::Sub | BinaryOp::SubUnchecked, 1) => Some(Simd128Op::Sub8),
        (BinaryOp::Sub | BinaryOp::SubUnchecked, 2) => Some(Simd128Op::Sub16),
        (BinaryOp::Sub | BinaryOp::SubUnchecked, 4) => Some(Simd128Op::Sub32),
        (BinaryOp::Sub | BinaryOp::SubUnchecked, 8) => Some(Simd128Op::Sub64),
        (BinaryOp::BitAnd, _) => Some(Simd128Op::BitAnd),
        (BinaryOp::BitOr | BinaryOp::BitOrDisjoint, _) => Some(Simd128Op::BitOr),
        (BinaryOp::BitXor, _) => Some(Simd128Op::BitXor),
        _ => None,
    }
}

fn splat_op_for(elem_bytes: u32) -> Simd128Op {
    match elem_bytes {
        1 => Simd128Op::Splat8,
        2 => Simd128Op::Splat16,
        4 => Simd128Op::Splat32,
        _ => Simd128Op::Splat64,
    }
}

/// Sound memory-range alias check combining O(1) `AliasDomain` with exact same-base
/// non-overlapping byte-interval disambiguation (unlocks SLP on in-place struct/array fields!).
fn mem_range_may_alias(
    func: &Function,
    base_a: ValueId,
    off_a: i64,
    size_a: i64,
    alias_a: AliasDomain,
    inst_b: ValueId,
    escape: EscapeState,
) -> bool {
    let rb = func.inst(inst_b);
    if !matches!(rb.op, Opcode::Load | Opcode::Store) {
        return true;
    }
    if !may_alias(alias_a, func.memory_access_alias(rb), escape) {
        return false;
    }
    let size_b = if rb.op == Opcode::Load {
        func.types.size_align(func.ty(inst_b)).map_or(8, |sa| sa.size) as i64
    } else {
        func.types
            .size_align(func.ty(ValueId(rb.b)))
            .map_or(8, |sa| sa.size) as i64
    };
    let (base_b, off_b) = decompose_addr(func, ValueId(rb.a), rb.aux);
    if base_a == base_b {
        // Exact non-overlapping byte ranges off the same base pointer never alias!
        let end_a = off_a.saturating_add(size_a);
        let end_b = off_b.saturating_add(size_b);
        if end_a <= off_b || end_b <= off_a {
            return false;
        }
    }
    true
}

fn is_mem_write_or_barrier(rec: &InstRec) -> bool {
    matches!(
        rec.op,
        Opcode::Store
            | Opcode::CopyBytes
            | Opcode::Escape
            | Opcode::Call
            | Opcode::CallIndirect
            | Opcode::InlineAsm
            | Opcode::Opaque
            | Opcode::BoundsCheck
            | Opcode::HeapAlloc
            | Opcode::HeapFree
    ) || rec.is_pinned()
        || (rec.op == Opcode::BinOp && decode_binop(rec.aux).may_trap())
}

fn is_mem_access_or_barrier(rec: &InstRec) -> bool {
    rec.op == Opcode::Load || is_mem_write_or_barrier(rec)
}

#[derive(Clone, Debug)]
enum SlpNode {
    Const(u128),
    Splat(ValueId),
    Load {
        lane0_addr: ValueId,
        lane0_off: u32,
        alias: AliasDomain,
    },
    BinOp {
        simd_op: Simd128Op,
        lhs: Box<SlpNode>,
        rhs: Box<SlpNode>,
    },
}

struct TreeMetrics {
    scalar_ops: u32,
    vec_ops: u32,
    has_compute_or_load: bool,
}

fn build_tree(
    func: &Function,
    lanes: &[ValueId],
    elem_bytes: u32,
    pos_map: &HashMap<ValueId, usize>,
    block_insts: &[ValueId],
    store_max_pos: usize,
    escape: EscapeState,
    depth: u32,
) -> Option<(SlpNode, TreeMetrics)> {
    if depth > MAX_TREE_DEPTH {
        return None;
    }
    let l = lanes.len();

    // 1. All lanes identical -> Splat (or packed constant if constant!).
    if lanes.iter().all(|&v| v == lanes[0]) {
        if let Some(c) = scalar_const_u64(func, lanes[0]) {
            let mut bytes = [0u8; 16];
            let le = c.to_le_bytes();
            let w = elem_bytes as usize;
            for k in 0..l {
                bytes[k * w..(k + 1) * w].copy_from_slice(&le[..w]);
            }
            return Some((
                SlpNode::Const(u128::from_le_bytes(bytes)),
                TreeMetrics {
                    scalar_ops: 1,
                    vec_ops: 1,
                    has_compute_or_load: false,
                },
            ));
        }
        return Some((
            SlpNode::Splat(lanes[0]),
            TreeMetrics {
                scalar_ops: 0,
                vec_ops: 1,
                has_compute_or_load: false,
            },
        ));
    }

    // 2. All lanes scalar constants -> packed 128-bit constant.
    if lanes.iter().all(|&v| scalar_const_u64(func, v).is_some()) {
        let mut bytes = [0u8; 16];
        let w = elem_bytes as usize;
        for (k, &v) in lanes.iter().enumerate() {
            let c = scalar_const_u64(func, v).unwrap();
            bytes[k * w..(k + 1) * w].copy_from_slice(&c.to_le_bytes()[..w]);
        }
        return Some((
            SlpNode::Const(u128::from_le_bytes(bytes)),
            TreeMetrics {
                scalar_ops: l as u32,
                vec_ops: 1,
                has_compute_or_load: false,
            },
        ));
    }

    // All remaining patterns require every lane to be defined in this block and distinct.
    let mut positions = Vec::with_capacity(l);
    for &v in lanes {
        let &p = pos_map.get(&v)?;
        if p >= store_max_pos || positions.contains(&p) {
            return None;
        }
        positions.push(p);
    }

    // 3. Consecutive scalar loads in this block -> single 16-byte load!
    if lanes.iter().all(|&v| func.inst(v).op == Opcode::Load) {
        let (base0, off0) = {
            let r0 = func.inst(lanes[0]);
            decompose_addr(func, ValueId(r0.a), r0.aux)
        };
        let mut ok = true;
        let combined_alias = func.memory_access_alias(func.inst(lanes[0]));
        for (k, &v) in lanes.iter().enumerate() {
            let r = func.inst(v);
            let sz = func.types.size_align(func.ty(v)).map_or(0, |sa| sa.size);
            if sz != u64::from(elem_bytes) {
                ok = false;
                break;
            }
            let (bk, ok_off) = decompose_addr(func, ValueId(r.a), r.aux);
            if bk != base0 || ok_off != off0 + (k as i64) * i64::from(elem_bytes) {
                ok = false;
                break;
            }
            // SharedUnknown is disjoint from an unescaped local; it
            // cannot summarize lanes with different proven domains.
            if func.memory_access_alias(r) != combined_alias {
                ok = false;
                break;
            }
        }
        if ok {
            let min_pos = *positions.iter().min().unwrap();
            // Verify NO aliasing write/barrier occurs between `min_pos` and `store_max_pos`
            // (so moving the 16-byte load to `store_max_pos` reads identical memory!).
            let safe = (min_pos..store_max_pos).all(|idx| {
                let u = block_insts[idx];
                let r = func.inst(u);
                if r.is_dead() || !is_mem_write_or_barrier(&r) {
                    return true;
                }
                if r.op == Opcode::Store
                    && !mem_range_may_alias(func, base0, off0, 16, combined_alias, u, escape)
                {
                    return true;
                }
                false
            });
            if safe {
                let r0 = func.inst(lanes[0]);
                return Some((
                    SlpNode::Load {
                        lane0_addr: ValueId(r0.a),
                        lane0_off: r0.aux,
                        alias: combined_alias,
                    },
                    TreeMetrics {
                        scalar_ops: l as u32,
                        vec_ops: 1,
                        has_compute_or_load: true,
                    },
                ));
            }
        }
    }

    // 4. Isomorphic binary op across all lanes -> `Simd128`!
    let r0 = func.inst(lanes[0]);
    if r0.op == Opcode::BinOp {
        let bop = decode_binop(r0.aux);
        if let Some(simd_op) = map_binop_to_simd(bop, elem_bytes)
            && lanes.iter().all(|&v| {
                let r = func.inst(v);
                r.op == Opcode::BinOp
                    && decode_binop(r.aux) == bop
                    && func.types.size_align(func.ty(v)).map_or(0, |sa| sa.size) == u64::from(elem_bytes)
            })
        {
            let lhs_lanes: Vec<ValueId> = lanes.iter().map(|&v| ValueId(func.inst(v).a)).collect();
            let rhs_lanes: Vec<ValueId> = lanes.iter().map(|&v| ValueId(func.inst(v).b)).collect();
            if let (Some((ln, lm)), Some((rn, rm))) = (
                build_tree(
                    func,
                    &lhs_lanes,
                    elem_bytes,
                    pos_map,
                    block_insts,
                    store_max_pos,
                    escape,
                    depth + 1,
                ),
                build_tree(
                    func,
                    &rhs_lanes,
                    elem_bytes,
                    pos_map,
                    block_insts,
                    store_max_pos,
                    escape,
                    depth + 1,
                ),
            ) {
                return Some((
                    SlpNode::BinOp {
                        simd_op,
                        lhs: Box::new(ln),
                        rhs: Box::new(rn),
                    },
                    TreeMetrics {
                        scalar_ops: lm.scalar_ops + rm.scalar_ops + l as u32,
                        vec_ops: lm.vec_ops + rm.vec_ops + 1,
                        has_compute_or_load: true,
                    },
                ));
            }
        }
    }

    None
}

fn emit_tree(
    func: &mut Function,
    node: &SlpNode,
    elem_bytes: u32,
    vec16_ty: kfrc_body::TyId,
    emitted: &mut Vec<ValueId>,
) -> ValueId {
    match node {
        SlpNode::Const(0) => {
            let cid = func.add_const(ConstData::VecZero);
            let v = func.alloc_inst(
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                vec16_ty,
                ValueFact::Unknown,
            );
            emitted.push(v);
            v
        }
        SlpNode::Const(raw) => {
            let u128_ty = func.types.intern(
                TypeShape::Int {
                    width: IntegerWidth::W128,
                    signed: false,
                },
                Some(SizeAlign { size: 16, align: 16 }),
            );
            let cid = func.add_const(ConstData::Scalar(*raw));
            let cv = func.alloc_inst(
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u128_ty,
                ValueFact::Unknown,
            );
            let v = func.alloc_inst(
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute),
                    cv.0,
                    0,
                ),
                vec16_ty,
                ValueFact::Unknown,
            );
            emitted.push(cv);
            emitted.push(v);
            v
        }
        SlpNode::Splat(scalar) => {
            let v = func.alloc_inst(
                InstRec::new(
                    Opcode::VecUnary,
                    AliasDomain::NONE,
                    encode_simd128(splat_op_for(elem_bytes)),
                    scalar.0,
                    0,
                ),
                vec16_ty,
                ValueFact::Unknown,
            );
            emitted.push(v);
            v
        }
        SlpNode::Load {
            lane0_addr,
            lane0_off,
            alias,
            ..
        } => {
            let v = func.alloc_inst(
                InstRec::new(Opcode::Load, *alias, *lane0_off, lane0_addr.0, 0),
                vec16_ty,
                ValueFact::Unknown,
            );
            emitted.push(v);
            v
        }
        SlpNode::BinOp { simd_op, lhs, rhs } => {
            let lv = emit_tree(func, lhs, elem_bytes, vec16_ty, emitted);
            let rv = emit_tree(func, rhs, elem_bytes, vec16_ty, emitted);
            let v = func.alloc_inst(
                InstRec::new(
                    Opcode::VecBinOp,
                    AliasDomain::NONE,
                    encode_simd128(*simd_op),
                    lv.0,
                    rv.0,
                ),
                vec16_ty,
                ValueFact::Unknown,
            );
            emitted.push(v);
            v
        }
    }
}

fn simd(
    f: &mut Function,
    b: BlockId,
    ty: kfrc_body::TyId,
    op: Simd128Op,
    a: ValueId,
    rhs: Option<ValueId>,
) -> ValueId {
    f.append_inst(
        b,
        InstRec::new(
            if rhs.is_some() {
                Opcode::VecBinOp
            } else {
                Opcode::VecUnary
            },
            AliasDomain::NONE,
            encode_simd128(op),
            a.0,
            rhs.map_or(0, |v| v.0),
        ),
        ty,
        ValueFact::Unknown,
    )
}

fn intern_vec16(func: &mut Function) -> kfrc_body::TyId {
    let u8_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    func.intern_simd_ty(u8_ty, 16)
}

#[derive(Clone, Copy)]
struct StoreCand {
    inst: ValueId,
    pos: usize,
    base: ValueId,
    off: i64,
    elem_bytes: u32,
    val: ValueId,
    addr: ValueId,
    raw_aux: u32,
    alias: AliasDomain,
}

fn vectorize_block(
    func: &mut Function,
    bb: BlockId,
    wide_sret_param: Option<ValueId>,
    narrow_loaded_slots: &HashSet<u32>,
    no_stlf: bool,
) -> u32 {
    let mut packs = 0u32;

    // Iterate up to 8 packs per block (re-scanning after each pack so indices stay exact).
    for _ in 0..8 {
        let insts = func.blocks[bb.index()].insts.clone();
        if insts.len() < 4 || insts.len() > MAX_BLOCK_INSTS {
            break;
        }
        let mut pos_map: HashMap<ValueId, usize> =
            HashMap::with_capacity_and_hasher(insts.len(), Default::default());
        let mut stores: Vec<StoreCand> = Vec::new();
        for (pos, &v) in insts.iter().enumerate() {
            pos_map.insert(v, pos);
            let rec = func.inst(v);
            if rec.is_dead() || rec.op != Opcode::Store {
                continue;
            }
            let val = ValueId(rec.b);
            let Some((bits, _)) = func.scalar_int_info(func.ty(val)) else {
                continue;
            };
            let elem_bytes = match bits {
                8 => 1,
                16 => 2,
                32 => 4,
                64 => 8,
                _ => continue,
            };
            let (base, off) = decompose_addr(func, ValueId(rec.a), rec.aux);
            stores.push(StoreCand {
                inst: v,
                pos,
                base,
                off,
                elem_bytes,
                val,
                addr: ValueId(rec.a),
                raw_aux: rec.aux,
                alias: func.memory_access_alias(rec),
            });
        }
        if stores.len() < 2 {
            break;
        }

        // Group by `(base, elem_bytes)`.
        let mut groups: HashMap<(ValueId, u32), Vec<StoreCand>> = HashMap::default();
        for s in stores {
            groups.entry((s.base, s.elem_bytes)).or_default().push(s);
        }

        let mut chosen: Option<(Vec<StoreCand>, SlpNode, usize)> = None;
        for ((base, elem_bytes), mut group) in groups {
            if no_stlf {
                if Some(base) == wide_sret_param {
                    continue;
                }
                if elem_bytes == 8 {
                    let brec = func.inst(base);
                    if !brec.is_dead()
                        && brec.op == Opcode::SlotAddr
                        && narrow_loaded_slots.contains(&brec.aux)
                    {
                        continue;
                    }
                }
            }
            let lanes = (16 / elem_bytes) as usize;
            if group.len() < lanes {
                continue;
            }
            group.sort_by_key(|s| (s.off, s.pos));
            // Deduplicate overwritten offsets: keep the latest store per offset only if no earlier
            // conflicting store sits between. Simply scan contiguous windows of unique offsets.
            let mut start = 0usize;
            while start + lanes <= group.len() {
                let win = &group[start..start + lanes];
                let contiguous = win
                    .iter()
                    .enumerate()
                    .all(|(k, s)| s.off == win[0].off + (k as i64) * i64::from(elem_bytes));
                if !contiguous {
                    start += 1;
                    continue;
                }
                let min_pos = win.iter().map(|s| s.pos).min().unwrap();
                let max_pos = win.iter().map(|s| s.pos).max().unwrap();
                let win_insts: Vec<ValueId> = win.iter().map(|s| s.inst).collect();
                let combined_alias = win[0].alias;
                if win[1..].iter().any(|s| s.alias != combined_alias) {
                    start += 1;
                    continue;
                }
                let escape = func.blocks[bb.index()].escape_out;
                // Check store-window safety: no other memory access/barrier between `min_pos` and `max_pos`
                // that may alias the 16-byte store range!
                let win_base = win[0].base;
                let win_off = win[0].off;
                let store_safe = (min_pos..max_pos).all(|idx| {
                    let u = insts[idx];
                    if win_insts.contains(&u) {
                        return true;
                    }
                    let r = func.inst(u);
                    if r.is_dead() || !is_mem_access_or_barrier(&r) {
                        return true;
                    }
                    if matches!(r.op, Opcode::Load | Opcode::Store)
                        && !mem_range_may_alias(func, win_base, win_off, 16, combined_alias, u, escape)
                    {
                        return true;
                    }
                    false
                });
                if !store_safe {
                    start += 1;
                    continue;
                }

                let val_lanes: Vec<ValueId> = win.iter().map(|s| s.val).collect();
                if let Some((tree, metrics)) = build_tree(
                    func,
                    &val_lanes,
                    elem_bytes,
                    &pos_map,
                    &insts,
                    max_pos,
                    escape,
                    0,
                ) {
                    let total_scalar = metrics.scalar_ops + lanes as u32;
                    let total_vec = metrics.vec_ops + 1;
                    // Profitable if we have vectorizable compute/loads AND strictly reduce inst count.
                    if metrics.has_compute_or_load && total_vec + 1 < total_scalar {
                        chosen = Some((win.to_vec(), tree, max_pos));
                        break;
                    }
                }
                start += 1;
            }
            if chosen.is_some() {
                break;
            }
        }

        let Some((win, tree, max_pos)) = chosen else {
            break;
        };

        let elem_bytes = win[0].elem_bytes;
        let vec16_ty = intern_vec16(func);
        let mut emitted = Vec::new();
        let vec_val = emit_tree(func, &tree, elem_bytes, vec16_ty, &mut emitted);
        let vec_store = func.alloc_inst(
            InstRec::new(
                Opcode::Store,
                win[0].alias,
                win[0].raw_aux,
                win[0].addr.0,
                vec_val.0,
            ),
            vec16_ty,
            ValueFact::Unknown,
        );
        emitted.push(vec_store);

        // Insert emitted vector instructions immediately after `max_pos`, then remove the `L` scalar stores.
        let insert_pos = max_pos + 1;
        for (i, &ev) in emitted.iter().enumerate() {
            func.blocks[bb.index()].insts.insert(insert_pos + i, ev);
        }
        let dead_stores: Vec<ValueId> = win.iter().map(|s| s.inst).collect();
        for &ds in &dead_stores {
            func.insts_mut()[ds.index()].mark_dead();
        }
        func.blocks[bb.index()]
            .insts
            .retain(|v| !dead_stores.contains(v));

        packs += 1;
    }

    packs
}

/// Run intra-block SLP vectorization across all non-cold blocks.
pub fn run_slp(func: &mut Function) -> SlpStats {
    let mut stats = SlpStats::default();
    let no_stlf = !kfrc_cfg_ir::PassEnv::get().is_disabled("wide_ret_no_slp_stlf");
    let wide_sret_param = if no_stlf
        && (matches!(func.calling_conv, CallingConv::WideMultiRegReturn { .. })
            || kfrc_cfg_ir::abi::sret_return_size(func)
                .is_some_and(|sz| (24..=48).contains(&sz) && sz % 8 == 0))
    {
        func.param_values.first().copied()
    } else {
        None
    };
    let mut narrow_loaded_slots: HashSet<u32> = HashSet::default();
    if no_stlf && !func.slots.is_empty() {
        for bi in 0..func.blocks.len() {
            for &v in &func.blocks[bi].insts {
                let rec = func.inst(v);
                if rec.is_dead() || rec.op != Opcode::Load {
                    continue;
                }
                let load_bytes = func.types.size_align(func.ty(v)).map_or(8, |sa| sa.size);
                if load_bytes <= 8 {
                    let (base, _) = decompose_addr(func, ValueId(rec.a), rec.aux);
                    let brec = func.inst(base);
                    if !brec.is_dead() && brec.op == Opcode::SlotAddr {
                        narrow_loaded_slots.insert(brec.aux);
                    }
                }
            }
        }
    }
    for bi in 0..func.blocks.len() {
        if func.blocks[bi].is_cold {
            continue;
        }
        stats.store_packs_vectorized += vectorize_block(
            func,
            BlockId(bi as u32),
            wide_sret_param,
            &narrow_loaded_slots,
            no_stlf,
        );
    }
    if stats.store_packs_vectorized > 0 {
        func.recompute_uses();
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, Mutability, PassMode, RecordedTypes};
    use kfrc_cfg_ir::eval::eval_function;
    use kfrc_cfg_ir::ir::{StackSlotDecl, Terminator, encode_binop};
    use kfrc_cfg_ir::verify::verify_function;

    fn test_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
        FunctionAbi {
            args: vec![PassMode::Direct; n_args],
            ret: if has_ret { PassMode::Direct } else { PassMode::Ignore },
            c_variadic: false,
        }
    }

    fn emit_const(f: &mut Function, bb: BlockId, val: u64, ty: kfrc_body::TyId) -> ValueId {
        let cid = f.add_const(ConstData::Scalar(u128::from(val)));
        f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            ty,
            ValueFact::Const(val),
        )
    }

    #[test]
    fn slp_vectorizes_4x_u32_add_and_store_and_matches_eval() {
        let mut types = RecordedTypes::new();
        let u32_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W32, signed: false },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u32_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut f = Function::new("slp_4x32", test_abi(0, true), u64_ty, types);
        let bb0 = f.new_block();
        let s_a = f.add_slot(StackSlotDecl {
            ty: u32_ty,
            size: 16,
            align: 16,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_b = f.add_slot(StackSlotDecl {
            ty: u32_ty,
            size: 16,
            align: 16,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let s_dst = f.add_slot(StackSlotDecl {
            ty: u32_ty,
            size: 16,
            align: 16,
            alias: AliasDomain::local(2),
            is_indirect_ret: false,
        });
        let pa = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_a.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let pb = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_b.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let pd = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(2), s_dst.0, 0, 0), ptr_ty, ValueFact::NonNull);

        for i in 0..4u32 {
            let ca = emit_const(&mut f, bb0, (i as u64 + 1) * 10, u32_ty);
            let cb = emit_const(&mut f, bb0, (i as u64 + 1) * 3, u32_ty);
            f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), i * 4, pa.0, ca.0), u32_ty, ValueFact::Unknown);
            f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(1), i * 4, pb.0, cb.0), u32_ty, ValueFact::Unknown);
        }

        // 4 isomorphic lanes: `dst[i] = a[i] + b[i]`
        for i in 0..4u32 {
            let la = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(0), i * 4, pa.0, 0), u32_ty, ValueFact::Unknown);
            let lb = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(1), i * 4, pb.0, 0), u32_ty, ValueFact::Unknown);
            let sum = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), la.0, lb.0), u32_ty, ValueFact::Unknown);
            f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(2), i * 4, pd.0, sum.0), u32_ty, ValueFact::Unknown);
        }

        // Read back dst[0..4] as two u64s and add them.
        let r0 = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(2), 0, pd.0, 0), u64_ty, ValueFact::Unknown);
        let r1 = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(2), 8, pd.0, 0), u64_ty, ValueFact::Unknown);
        let out = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), r0.0, r1.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(out));

        f.recompute_uses();
        verify_function(&f).unwrap();

        // A store through a substituted pointer must not move ahead
        // of lane zero when combining the four loads.
        for raw in [AliasDomain::SHARED_UNKNOWN, AliasDomain::NONE] {
            let mut hazard = f.clone();
            let pos = hazard.blocks[0].insts.iter().position(|&v| hazard.inst(v).op == Opcode::Load).unwrap();
            let late = emit_const(&mut hazard, bb0, 333, u32_ty);
            hazard.blocks[0].insts.pop();
            let store = hazard.alloc_inst(InstRec::new(Opcode::Store, raw, 0, pa.0, late.0), u32_ty, ValueFact::Unknown);
            hazard.blocks[0].insts.splice(pos + 1..pos + 1, [late, store]);
            hazard.analyze_cfg_and_uses();
            let before = eval_function(&hazard, &[], &HashMap::default()).unwrap().value;
            run_slp(&mut hazard);
            verify_function(&hazard).unwrap();
            assert_eq!(eval_function(&hazard, &[], &HashMap::default()).unwrap().value, before);
        }

        let orig = f.clone();
        let st = run_slp(&mut f);
        assert_eq!(st.store_packs_vectorized, 1);
        verify_function(&f).unwrap();
        assert!(
            f.insts().iter().any(|r| !r.is_dead() && r.op == Opcode::VecBinOp),
            "SLP must emit VecBinOp Add32"
        );

        let empty = HashMap::default();
        let e1 = eval_function(&orig, &[], &empty).unwrap();
        let e2 = eval_function(&f, &[], &empty).unwrap();
        assert_eq!(e1.value, e2.value);
    }
}
