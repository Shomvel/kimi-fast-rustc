//! Process eight consecutive four-byte iterations per batch.
//! Keep at least one original iteration: values live at the exit are still defined
//! by the original body, including the final pointer and individual lane updates.
use super::*;
use crate::reducers::emit_scalar_const;
use kfrc_cfg_ir::pointer::scalar_const_u64;

mod phases;

const STEP: u32 = 32;

pub(super) struct Countdown {
    // Positions after packing: two scalar parameters, followed by the two vectors.
    ptr: usize,
    len: usize,
    ptr_ty: TyId,
    flag: TyId,
    alias: AliasDomain,
}

impl Countdown {
    pub(super) fn recognize(f: &Function, m: &Pack) -> Option<Self> {
        let h = &f.blocks[m.head.index()];
        let first = m.lanes[0];
        if h.params.len() != 2 * LANES + 2 || first.offset != 0 {
            return None;
        }
        // Do not elide memory accesses in iterations replaced by the wide loop.
        if h.insts.iter().any(|&v| {
            let r = f.inst(v);
            !r.is_dead() && r.op == Opcode::Load && !m.lanes.iter().any(|l| l.load == v)
        }) {
            return None;
        }
        let cmp = f.inst(m.cond);
        if cmp.op != Opcode::BinOp || cmp.is_signed() {
            return None;
        }
        let op = decode_binop(cmp.aux);
        let rem = match (m.self_on_true, op) {
            (true, BinaryOp::Ge) | (false, BinaryOp::Lt)
                if scalar_const_u64(f, ValueId(cmp.b)) == Some(4) =>
            {
                ValueId(cmp.a)
            }
            (true, BinaryOp::Le) | (false, BinaryOp::Gt)
                if scalar_const_u64(f, ValueId(cmp.a)) == Some(4) =>
            {
                ValueId(cmp.b)
            }
            _ => return None,
        };
        let sub = f.inst(rem);
        if sub.op != Opcode::BinOp
            || !matches!(
                decode_binop(sub.aux),
                BinaryOp::Sub | BinaryOp::SubUnchecked
            )
            || scalar_const_u64(f, ValueId(sub.b)) != Some(4)
            || !matches!(f.scalar_int_info(f.ty(rem)), Some((32 | 64, false)))
        {
            return None;
        }
        let scalar: Vec<_> = (0..h.params.len())
            .filter(|&i| !m.lanes.iter().any(|l| i == l.accum || i == l.sum))
            .collect();
        let len = scalar
            .iter()
            .position(|&i| h.params[i].0 == sub.a && m.next[i] == rem)?;
        let ptr = 1 - len;
        let base = first.base;
        let br = f.inst(base);
        let param = h.params[scalar[ptr]];
        // ABI lowering may type the loop phi as a machine word and restore the pointer via PtrToPtr.
        if base != param
            && !(br.op == Opcode::Cast
                && decode_cast(br.aux) == CastKind::PtrToPtr
                && br.a == param.0)
        {
            return None;
        }
        let bump = f.inst(m.next[scalar[ptr]]);
        if bump.op != Opcode::FieldAddr || bump.a != base.0 || bump.aux != 4 {
            return None;
        }
        Some(Self {
            ptr,
            len,
            ptr_ty: f.ty(base),
            flag: f.ty(m.cond),
            alias: first.alias,
        })
    }

    fn cursor(&self, f: &mut Function, block: BlockId, ptr: ValueId) -> ValueId {
        if f.ty(ptr) == self.ptr_ty {
            ptr
        } else {
            f.append_inst(
                block,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    kfrc_cfg_ir::ir::encode_cast(CastKind::PtrToPtr),
                    ptr.0,
                    0,
                ),
                self.ptr_ty,
                ValueFact::Unknown,
            )
        }
    }

    fn advance(
        &self,
        f: &mut Function,
        block: BlockId,
        ptr: ValueId,
        n: ValueId,
        step: ValueId,
    ) -> [ValueId; 2] {
        let p = f.append_inst(
            block,
            InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, STEP, ptr.0, 0),
            self.ptr_ty,
            ValueFact::Unknown,
        );
        let rem = f.append_inst(
            block,
            InstRec::binop(BinaryOp::Sub, false, n.0, step.0),
            f.ty(n),
            ValueFact::Unknown,
        );
        if self.ptr == 0 { [p, rem] } else { [rem, p] }
    }

    pub(super) fn add_prefix(
        &self,
        f: &mut Function,
        tail: BlockId,
        pre: BlockId,
        seeds: &[ValueId],
        zero: ValueId,
    ) {
        let pre = self.phased_prefix(f, tail, pre, seeds, zero);
        let wide = f.new_block();
        let vec_ty = f.ty(zero);
        let params: Vec<_> = (0..4)
            .map(|i| f.add_block_param(wide, f.ty(f.blocks[tail.index()].params[i])))
            .collect();
        let n = params[self.len];
        let step = emit_scalar_const(f, pre, STEP.into(), f.ty(n));
        let limit = emit_scalar_const(f, pre, (STEP + 4).into(), f.ty(n));
        let ptr = self.cursor(f, wide, params[self.ptr]);
        let (da0, db0) = deltas16(f, wide, vec_ty, ptr, 0, self.alias, zero);
        let (da1, db1) = deltas16(f, wide, vec_ty, ptr, 16, self.alias, zero);
        // Concatenation: the earlier four inputs contribute to all four later sums.
        // 8*255 and (8+...+1)*255 fit in unsigned 16-bit lanes.
        let da = simd(f, wide, vec_ty, S::Add16, da0, Some(da1));
        let db = simd(f, wide, vec_ty, S::Add16, db0, Some(db1));
        let carry = simd(f, wide, vec_ty, S::Shl16Imm(2), da0, None);
        let db = simd(f, wide, vec_ty, S::Add16, db, Some(carry));
        let da = simd(f, wide, vec_ty, S::UnpackLo16, da, Some(zero));
        let db = simd(f, wide, vec_ty, S::UnpackLo16, db, Some(zero));
        let a8 = simd(f, wide, vec_ty, S::Shl32Imm(3), params[2], None);
        let db = simd(f, wide, vec_ty, S::Add32, db, Some(a8));
        let mut next = params.clone();
        next[2] = simd(f, wide, vec_ty, S::Add32, params[2], Some(da));
        next[3] = simd(f, wide, vec_ty, S::Add32, params[3], Some(db));
        let advance = self.advance(f, wide, ptr, n, step);
        next[..2].copy_from_slice(&advance);
        for (src, args) in [(pre, seeds), (wide, next.as_slice())] {
            let cond = f.append_inst(
                src,
                InstRec::binop(BinaryOp::Ge, false, args[self.len].0, limit.0),
                self.flag,
                ValueFact::Unknown,
            );
            let wide_args = f.push_edge_args(args);
            let tail_args = f.push_edge_args(args);
            f.set_term(
                src,
                Terminator::Branch {
                    cond,
                    then_target: JumpTarget {
                        block: wide,
                        args: wide_args,
                    },
                    else_target: JumpTarget {
                        block: tail,
                        args: tail_args,
                    },
                },
            );
        }
    }
}

/// Compute four independent lane sums and weighted sums in the low four words.
/// L = [w0, w1], H = [w2, w3]. In each lane the weighted sum is
/// sum + (w0+w2) + 2*(w0+w1) = 4*w0 + 3*w1 + 2*w2 + w3.
fn deltas16(
    f: &mut Function,
    b: BlockId,
    ty: TyId,
    ptr: ValueId,
    off: u32,
    alias: AliasDomain,
    zero: ValueId,
) -> (ValueId, ValueId) {
    let bytes = f.append_inst(
        b,
        InstRec::new(Opcode::Load, alias, off, ptr.0, 0),
        ty,
        ValueFact::Unknown,
    );
    let lo = simd(f, b, ty, S::UnpackLo8, bytes, Some(zero));
    let hi = simd(f, b, ty, S::UnpackHi8, bytes, Some(zero));
    let pair = simd(f, b, ty, S::Add16, lo, Some(hi));
    let high = simd(f, b, ty, S::Psrldq(8), pair, None);
    let sum = simd(f, b, ty, S::Add16, pair, Some(high));
    let odd = simd(f, b, ty, S::Psrldq(8), lo, None);
    let first = simd(f, b, ty, S::Add16, lo, Some(odd));
    let twice = simd(f, b, ty, S::Shl16Imm(1), first, None);
    let extra = simd(f, b, ty, S::Add16, pair, Some(twice));
    (sum, simd(f, b, ty, S::Add16, sum, Some(extra)))
}
